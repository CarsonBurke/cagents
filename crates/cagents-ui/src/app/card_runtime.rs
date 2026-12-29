//! Per-card runtime states, browser address bar state, pull-request pane state,
//! cached card chrome/labels, and pointer-hover focus bookkeeping.

use std::path::{Path, PathBuf};

use cagents_terminal_client::TerminalSurface;
use cosmic::widget;
use url::Url;

#[cfg(target_os = "linux")]
use crate::browser::{BrowserHandle, BrowserLifecycle, InputMethodState};
#[cfg(target_os = "linux")]
use crate::location::SanitizedLocation;
use crate::model::{CardId, CardKind, ProjectId, WorkspaceDestination};
use crate::pull_request_review;
use crate::repository::CancellationToken;
use crate::repository_widget::{AskedLines, RepositoryRuntime};
use crate::sidebar::{self, SidebarAction};
use crate::ui_controls::Icon;
use crate::workspace_widget;

#[cfg(target_os = "linux")]
use super::browser_document;
use super::{
    CaptionSource, MutationKind, card_accessible_name, card_close_name, card_control_id, chat_ui,
    chrome_ui, terminal_failure,
};

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BrowserAddress {
    Location {
        authoritative: Url,
        presented: SanitizedLocation,
    },
    UserInput(String),
}

#[cfg(target_os = "linux")]
impl BrowserAddress {
    pub(super) fn location(url: &Url) -> Self {
        Self::Location {
            authoritative: url.clone(),
            presented: SanitizedLocation::from(url),
        }
    }

    /// Page navigation updates the persisted location independently of an
    /// unsubmitted address draft, including after the field loses focus.
    pub(super) fn report_location(&mut self, url: &Url) {
        if matches!(self, Self::Location { .. }) {
            *self = Self::location(url);
        }
    }

    pub(super) fn user_input(value: String) -> Self {
        Self::UserInput(value)
    }

    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Location { presented, .. } => presented.as_str(),
            Self::UserInput(value) => value,
        }
    }

    pub(super) fn editable_str(&self, focused: bool) -> &str {
        if let Self::Location { authoritative, .. } = self {
            let local = match authoritative.host() {
                Some(url::Host::Domain(host)) => {
                    host == "localhost" || host.ends_with(".localhost")
                }
                Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unique_local(),
                None => false,
            };
            if focused || local || authoritative.scheme() == "file" {
                return authoritative.as_str();
            }
        }
        self.as_str()
    }

    /// Resolves the value to navigate without deriving authority from its
    /// redacted presentation. A restored or reported location therefore keeps
    /// its complete URL when the user submits the unchanged address, while a
    /// submitted draft is immediately replaced by its safe presentation.
    #[cfg(test)]
    pub(super) fn submit(&mut self) -> Result<Url, ()> {
        self.submit_with_search("https://duckduckgo.com/?q={query}")
    }

    pub(super) fn submit_with_search(&mut self, search_url: &str) -> Result<Url, ()> {
        let result = match self {
            Self::Location { authoritative, .. } => Ok(authoritative.clone()),
            Self::UserInput(value) => {
                crate::location::navigation_url_with_search(value, search_url)
            }
        };

        match result {
            Ok(url) => {
                *self = Self::location(&url);
                Ok(url)
            }
            Err(_) => Err(()),
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) struct BrowserRuntime {
    pub(super) handle: BrowserHandle,
    pub(super) ime: Option<InputMethodState>,
    pub(super) lifecycle: BrowserLifecycle,
    pub(super) address: BrowserAddress,
    /// Which of the pane's own controls has the keyboard, or `None` while its
    /// page may take the typing. What moves the keyboard says so here at
    /// once, and [`browser_view::reports_typing`] corrects it with what the
    /// toolbar finds focused.
    ///
    /// [`browser_view::reports_typing`]: super::browser_view::reports_typing
    pub(super) typing: Option<ChromeControl>,
    pub(super) address_error: bool,
    /// Its page's certificate can't be verified, and the person let it stand.
    pub(super) unverified: bool,
    /// Its page can't load more until it is reloaded, and the person hasn't
    /// put that off.
    pub(super) cut_off: bool,
    /// Its page opens once another version of cagents lets go of the browser.
    pub(super) waiting: bool,
    /// Its page, an agent's, is in another window.
    pub(super) elsewhere: bool,
    /// The pointer's shape over the page, from engines that report it.
    pub(super) cursor: Option<cosmic::iced::mouse::Interaction>,
    pub(super) load_state: Option<String>,
    /// The title the page last reported, kept here and nowhere else. Read it
    /// through [`Cagents::page_title`], which says where it may show.
    pub(super) title: Option<String>,
    /// A page the browser loaded and couldn't show, such as a PDF, which the
    /// pane shows in its place.
    pub(super) document: Option<Box<browser_document::BrowserDocument>>,
    /// The find bar, while it is open over the page.
    pub(super) find: Option<super::browser_view::Find>,
    /// The dialog the page waits on.
    pub(super) dialog: Option<super::browser_dialog::Asked>,
    /// How large the page shows, in percent of its own size.
    pub(super) zoom: u32,
    /// The agent profile the page runs in, or `None` for the person's.
    pub(super) profile: Option<crate::browser::Profile>,
    /// Its agent controls it, as the engine was last told.
    pub(super) driven: bool,
    /// An agent's DevTools connection is on the page now.
    pub(super) agent_connected: bool,
    /// The pane whose page opened this one's as a window.
    pub(super) opener: Option<CardId>,
    /// Where the page is, once another window went somewhere else with the
    /// tab and the saved session followed that window. It is `None` while the
    /// saved session is where the page is.
    pub(super) kept: Option<Box<crate::model::BrowserSession>>,
}

#[cfg(target_os = "linux")]
impl BrowserRuntime {
    /// Tells the engine that another window went to `session` with the tab.
    pub(super) fn follow_page(&self, session: &crate::model::BrowserSession) {
        // An engine that is gone says so itself.
        let _ = self.handle.follow_page(
            session.current_url.clone(),
            session.history.clone(),
            session.history_index,
        );
    }
}

/// A control of a browser pane's toolbar or find bar.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeControl {
    /// The address field.
    Address,
    /// The find bar's field.
    Find,
    /// Any other, such as a button reached with Tab.
    Other,
}

pub(super) enum CardRuntime {
    Loading,
    Failed(terminal_failure::Failure),
    Completed,
    Terminal(TerminalSurface),
    Chat(Box<chat_ui::Runtime>),
    #[cfg(target_os = "linux")]
    Browser(Box<BrowserRuntime>),
    Repository(Box<RepositoryRuntime>),
    PullRequests(Box<PullRequestPane>),
    /// The settings pane. Its drafts are the window's, not the card's, so
    /// the runtime only marks that the card is ready.
    Settings,
    Accounts,
    Automations,
    Work,
}

impl CardRuntime {
    /// The runtime for a utility pane kind.
    pub(super) fn utility(kind: &CardKind) -> Self {
        match kind {
            CardKind::Settings => Self::Settings,
            CardKind::Accounts => Self::Accounts,
            CardKind::Automations => Self::Automations,
            CardKind::Work => Self::Work,
            _ => unreachable!("only utility panes have a utility runtime"),
        }
    }

    /// Applies surface visibility to this pane runtime.
    ///
    /// Exhaustive across all [`CardRuntime`] variants so any new surface-backed
    /// pane kind must declare its visibility hook at compile time.
    pub(super) fn set_visible(&mut self, visible: bool) -> Result<(), String> {
        match self {
            // A terminal whose daemon connection has ended for good already
            // says so in its pane, and the next attachment applies visibility
            // as it starts; that matches a disconnected chat.
            Self::Terminal(surface) => match if visible {
                surface.reveal()
            } else {
                surface.hide()
            } {
                Ok(()) | Err(crate::terminal::TerminalSendError::Closed) => Ok(()),
                Err(error) => Err(error.to_string()),
            },
            Self::Chat(runtime) => runtime.set_visible(visible),
            #[cfg(target_os = "linux")]
            Self::Browser(browser) => browser
                .handle
                .set_visible(visible)
                .map_err(|error| error.to_string()),
            Self::Loading
            | Self::Failed(_)
            | Self::Completed
            | Self::Repository(_)
            | Self::PullRequests(_)
            | Self::Settings
            | Self::Accounts
            | Self::Automations
            | Self::Work => Ok(()),
        }
    }

    /// Hides and blurs a pane surface that is leaving the strip while its
    /// backing session continues elsewhere.
    pub(super) fn hide_departing(&mut self) {
        match self {
            Self::Terminal(surface) => {
                let _ = surface.focus(false);
                let _ = surface.hide();
            }
            Self::Chat(runtime) => {
                let _ = runtime.set_visible(false);
            }
            #[cfg(target_os = "linux")]
            Self::Browser(browser) => {
                let _ = browser.handle.set_visible(false);
            }
            Self::Loading
            | Self::Failed(_)
            | Self::Completed
            | Self::Repository(_)
            | Self::PullRequests(_)
            | Self::Settings
            | Self::Accounts
            | Self::Automations
            | Self::Work => {}
        }
    }

    /// Restores a hibernated pane runtime into hot residency. Returns `None`
    /// when hydration settles asynchronously (loading cards and CEF browsers).
    pub(super) fn hydrate(&self, visible: bool) -> Option<Result<(), String>> {
        match self {
            Self::Terminal(handle) => {
                Some(handle.restore(visible).map_err(|error| error.to_string()))
            }
            #[cfg(target_os = "linux")]
            Self::Browser(browser) => match browser
                .handle
                .restore()
                .and_then(|()| browser.handle.set_visible(visible))
            {
                Ok(()) => None,
                Err(error) => Some(Err(error.to_string())),
            },
            Self::Loading => None,
            Self::Failed(_)
            | Self::Completed
            | Self::Chat(_)
            | Self::Repository(_)
            | Self::PullRequests(_)
            | Self::Settings
            | Self::Accounts
            | Self::Automations
            | Self::Work => Some(Ok(())),
        }
    }

    /// Hibernates a hot pane runtime when it has been offscreen past its grace
    /// window.
    pub(super) fn hibernate(&self) -> Result<(), String> {
        match self {
            Self::Terminal(handle) => handle.hibernate().map_err(|error| error.to_string()),
            #[cfg(target_os = "linux")]
            Self::Browser(browser) => browser
                .handle
                .hibernate()
                .map_err(|error| error.to_string()),
            Self::Loading
            | Self::Failed(_)
            | Self::Completed
            | Self::Chat(_)
            | Self::Repository(_)
            | Self::PullRequests(_)
            | Self::Settings
            | Self::Accounts
            | Self::Automations
            | Self::Work => Ok(()),
        }
    }

    /// Whether this pane holds work that must finish before an in-place app
    /// restart or upgrade.
    pub(super) fn restart_blocker(&self) -> Option<&'static str> {
        match self {
            Self::Chat(runtime) => runtime.restart_blocker(),
            Self::PullRequests(runtime) => runtime.review.restart_blocker(),
            Self::Loading
            | Self::Failed(_)
            | Self::Completed
            | Self::Terminal(_)
            | Self::Repository(_)
            | Self::Settings
            | Self::Accounts
            | Self::Automations
            | Self::Work => None,
            #[cfg(target_os = "linux")]
            Self::Browser(_) => None,
        }
    }

    /// Whether unsaved edits or an active save block closing or navigating away
    /// from this pane.
    pub(super) fn blocks_navigation(&self) -> bool {
        match self {
            Self::Repository(runtime) => runtime.blocks_navigation(),
            Self::Loading
            | Self::Failed(_)
            | Self::Completed
            | Self::Terminal(_)
            | Self::Chat(_)
            | Self::PullRequests(_)
            | Self::Settings
            | Self::Accounts
            | Self::Automations
            | Self::Work => false,
            #[cfg(target_os = "linux")]
            Self::Browser(_) => false,
        }
    }

    /// Whether this pane has an asynchronous save in flight.
    pub(super) fn is_saving(&self) -> bool {
        match self {
            Self::Repository(runtime) => runtime.is_saving(),
            Self::Loading
            | Self::Failed(_)
            | Self::Completed
            | Self::Terminal(_)
            | Self::Chat(_)
            | Self::PullRequests(_)
            | Self::Settings
            | Self::Accounts
            | Self::Automations
            | Self::Work => false,
            #[cfg(target_os = "linux")]
            Self::Browser(_) => false,
        }
    }
}

/// The pull request card: a review beside a standalone repository runtime
/// that renders whichever file the review selects.
///
/// The runtime is never asked for the worktree's files; it only ever shows
/// committed content from the fetched pull request range, so the working
/// tree is left alone and the card cannot dirty it.
pub(super) struct PullRequestPane {
    pub(super) repository: PathBuf,
    pub(super) review: pull_request_review::State,
    pub(super) runtime: RepositoryRuntime,
    /// The pull request a restored card was showing, opened once the
    /// project's GitHub state has loaded enough to name the repository.
    pub(super) pending_number: Option<u64>,
    pub(super) file_panel_width: f32,
    pub(super) file_panel_collapsed: Option<bool>,
    /// The address and commit of the pull request last noted as read.
    pub(super) read: Option<(String, String)>,
    /// The person opened or acted on what is shown since it was last noted.
    /// What a refresh brings under a pane left open waits for that.
    pub(super) attended: bool,
    /// The pull request that was opened from the candidates, whose list a
    /// step from it then goes through, until the pane leaves it.
    pub(super) from_candidates: Option<u64>,
    /// The comment box is to have the keyboard once it is drawn.
    pub(super) focus_answer: bool,
    /// Which way to go on through the candidates once the draft just sent is
    /// saved as gone.
    pub(super) goes_on: Option<bool>,
    /// Lines of it on their way to the chat of whoever made it.
    pub(super) asking_about: Vec<AskedLines>,
    /// The file last chosen was opened from its row with the keyboard; see
    /// [`super::Cagents::return_to_file_row`].
    pub(super) opened_file: Option<OpenedFile>,
    /// A branch without a pull request that was opened from the candidates.
    /// The pane shows what it changes until a pull request is asked for.
    pub(super) branch: Option<Box<crate::candidates_ui::BranchPage>>,
}

/// A file opened from its row in a pull request pane's file list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OpenedFile {
    /// Whether its diff takes the keyboard once it is drawn.
    pub(super) owed: bool,
}

impl PullRequestPane {
    /// Whether its lists or a review are on it, rather than beneath a branch,
    /// where they need no reads. They catch up once the branch is gone.
    pub(super) fn shows_review(&self) -> bool {
        self.branch.is_none()
    }

    /// Forgets that a pull request came from the candidates once the pane
    /// shows neither it nor why it didn't open.
    pub(super) fn keep_origin(&mut self) {
        let review = &self.review;
        self.from_candidates = self
            .from_candidates
            .filter(|number| review.is_on(*number) || review.unfound() == Some(*number));
        if self.from_candidates.is_none() {
            self.leave_candidates();
        }
    }

    /// Has what is shown be a pull request opened by itself.
    pub(super) fn leave_candidates(&mut self) {
        self.from_candidates = None;
        self.focus_answer = false;
        self.goes_on = None;
    }

    pub(super) fn project(&self, model: &sidebar::SidebarModel) -> Option<ProjectId> {
        model
            .projects
            .iter()
            .find(|project| project.repository == self.repository)
            .map(|project| project.id)
    }
}

/// Whether a pull request card is too narrow to show its side panel beside
/// what is being read.
pub(super) fn narrow_review(width: f32) -> bool {
    width < 640.0
}

/// Whether a pull request card `width` wide hides its side panel: the
/// person's choice, or else whether a narrow card needs the room for the
/// pull request's description or a file's diff. Until one is chosen the panel
/// holds the pull requests to choose from, and the rest of the card is empty,
/// so it is never folded away unasked. One of the candidates is read on a
/// single page, with its files beneath its description.
pub(super) fn review_files_collapsed(pane: &PullRequestPane, width: f32) -> bool {
    pane.file_panel_collapsed.unwrap_or(
        (pane.review.is_open() || pane.review.open_issue().is_some())
            && (narrow_review(width)
                || (pane.from_candidates.is_some() && pane.review.shows_description())),
    )
}

/// What a pull request pane with no review open says in place of one, and
/// the page it offers. With `explain`, a pane that can't list pull requests
/// says why here, since the side panel that says so is folded away. Without
/// a stated reason (a restored pane whose source is still being found) it
/// keeps the ordinary prompt.
pub(super) fn review_placeholder(
    review: &pull_request_review::State,
    explain: bool,
) -> (&str, Option<&Url>) {
    match review.unavailable() {
        (Some(reason), link) if explain && review.source().is_none() => (reason, link),
        _ if review.shows_issues() => ("Select an issue", None),
        _ => ("Select a pull request", None),
    }
}

/// Static chrome strings for a card kind.
pub(super) struct CardLabels {
    pub(super) type_label: &'static str,
    pub(super) icon: Icon,
    pub(super) starting: &'static str,
    pub(super) unavailable: &'static str,
}

/// What a terminal tab whose number could show is titled, resolved once per
/// projection: before any tab is dressed, which tabs show their numbers
/// depends on every tab's title in the scope.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TerminalTabTitle {
    /// The checkout whose terminals are numbered together.
    pub(super) scope: PathBuf,
    /// The title as its pane reports it, before a launch fallback.
    pub(super) reported: String,
    /// The title as the narrowest surface naming the tab shows it: a sidebar
    /// row or the workspace switcher drops the checkout's own directory
    /// ("fish · casmi" reads "fish"), so tabs alike there are told apart too.
    pub(super) key: String,
}

/// Inputs that can change a terminal's presentation. Ordinary runtime wakes
/// reuse the numbered title instead of allocating it again for every pane.
#[derive(Debug)]
pub(super) struct TerminalTitleSource {
    pub(super) reported: String,
    pub(super) directory: PathBuf,
    pub(super) program: String,
    /// The number the title shows, only for a tab titled as another is.
    pub(super) ordinal: Option<u32>,
    pub(super) fallback: bool,
}

impl TerminalTitleSource {
    pub(super) fn fallback(title: &str) -> bool {
        // The host supplies a process/cwd fallback when OSC is absent. A
        // nonempty reported title is authoritative even if it is a basename.
        title.is_empty()
    }

    pub(super) fn describes(
        &self,
        title: &str,
        directory: &Path,
        program: &str,
        ordinal: Option<u32>,
    ) -> bool {
        let fallback = Self::fallback(title);
        self.reported == title
            && self.ordinal == ordinal
            && self.fallback == fallback
            && (!fallback || (self.directory == directory && self.program == program))
    }
}

/// Widget ids and accessible names for one card.
///
/// Both embed the card id and title, so they are built when a card appears or
/// is renamed instead of once per rendered frame. Reusing an id also keeps the
/// card's accessibility node stable across frames.
#[derive(Debug)]
pub(super) struct CardChrome {
    pub(super) tooltip: String,
    pub(super) focus_id: widget::Id,
    pub(super) title_id: widget::Id,
    pub(super) tab_id: widget::Id,
    pub(super) container_id: widget::Id,
    pub(super) close_id: widget::Id,
    pub(super) resize_id: widget::Id,
    pub(super) inspector_toggle_id: widget::Id,
    pub(super) inspector_resize_id: widget::Id,
    #[cfg(target_os = "linux")]
    pub(super) browser_back_id: widget::Id,
    #[cfg(target_os = "linux")]
    pub(super) browser_forward_id: widget::Id,
    #[cfg(target_os = "linux")]
    pub(super) browser_reload_id: widget::Id,
    pub(super) browser_address_id: widget::Id,
    pub(super) type_label: &'static str,
    /// What the pane is called, in its tab and wherever else one is named.
    pub(super) title: String,
    /// The page's own title, which the tab of a page the person opened shows
    /// in place of `title`, its site.
    pub(super) page_title: Option<String>,
    /// How wide the tab's title is, whichever it shows.
    pub(super) title_width: f32,
    /// The number at the end of `title`, for one titled as another beside it.
    pub(super) number_suffix: Option<String>,
    pub(super) terminal_title_source: Option<TerminalTitleSource>,
    pub(super) focused_name: String,
    pub(super) caption: String,
    /// What `caption` was formatted from; `None` for chrome built from a
    /// caption alone, which is never reused.
    pub(super) caption_source: Option<CaptionSource<'static>>,
    pub(super) unfocused_name: String,
    pub(super) resize_name: String,
    pub(super) close_name: String,
    /// Where a pane shown in another project works, as "Works in api ·
    /// main" (#6630, #6997); `None` for one working where it is shown.
    pub(super) works_in: Option<String>,
}

impl CardChrome {
    pub(super) fn new(id: CardId, type_label: &'static str, title: &str, caption: &str) -> Self {
        Self {
            tooltip: if caption.is_empty() {
                title.to_owned()
            } else {
                format!("{title}\n{caption}")
            },
            focus_id: workspace_widget::card_focus_id(id),
            title_id: card_control_id(id, "title"),
            tab_id: card_control_id(id, "tab"),
            container_id: workspace_widget::card_widget_id(id),
            close_id: card_control_id(id, "close"),
            resize_id: card_control_id(id, "resize"),
            inspector_toggle_id: card_control_id(id, "inspector.toggle"),
            inspector_resize_id: card_control_id(id, "inspector.resize"),
            #[cfg(target_os = "linux")]
            browser_back_id: card_control_id(id, "browser.back"),
            #[cfg(target_os = "linux")]
            browser_forward_id: card_control_id(id, "browser.forward"),
            #[cfg(target_os = "linux")]
            browser_reload_id: card_control_id(id, "browser.reload"),
            browser_address_id: card_control_id(id, "browser.address"),
            type_label,
            title: title.to_owned(),
            page_title: None,
            title_width: chrome_ui::measure_tab_title(title),
            number_suffix: None,
            terminal_title_source: None,
            caption: caption.to_owned(),
            caption_source: None,
            focused_name: card_accessible_name(type_label, title, caption, true),
            unfocused_name: card_accessible_name(type_label, title, caption, false),
            resize_name: format!("Resize {type_label} pane {title}"),
            close_name: card_close_name(type_label, title),
            works_in: None,
        }
    }

    /// Shows `page` in the tab, its tooltip and what a screen reader reads of
    /// it, the last two beside the address, which a page can't write.
    pub(super) fn with_page_title(mut self, page: Option<&str>) -> Self {
        if let Some(page) = page {
            self.tooltip = format!("{page}\n{}", self.caption);
            self.title_width = chrome_ui::PAGE_TITLE_WIDTH;
            self.focused_name = card_accessible_name(self.type_label, page, &self.caption, true);
            self.unfocused_name = card_accessible_name(self.type_label, page, &self.caption, false);
            self.close_name = card_close_name(self.type_label, page);
            self.page_title = Some(page.to_owned());
        }
        self
    }

    /// The title the tab shows.
    pub(super) fn tab_title(&self) -> &str {
        self.page_title.as_deref().unwrap_or(&self.title)
    }

    pub(super) fn with_caption_source(mut self, source: CaptionSource<'static>) -> Self {
        self.caption_source = Some(source);
        self
    }

    /// Names where the pane works, for one shown in another project:
    /// in its tooltip and both accessible names, which the tab's mark stands
    /// for.
    pub(super) fn with_works_in(mut self, works_in: Option<String>) -> Self {
        if let Some(works_in) = &works_in {
            for text in [
                &mut self.tooltip,
                &mut self.focused_name,
                &mut self.unfocused_name,
            ] {
                text.push_str(if text.is_empty() { "" } else { "\n" });
                text.push_str(works_in);
            }
        }
        self.works_in = works_in;
        self
    }

    pub(super) fn describes(
        &self,
        type_label: &str,
        title: &str,
        page: Option<&str>,
        caption: &CaptionSource<'_>,
        works_in: Option<&str>,
    ) -> bool {
        self.type_label == type_label
            && self.title == title
            && self.page_title.as_deref() == page
            && self.caption_source.as_ref() == Some(caption)
            && self.works_in.as_deref() == works_in
    }

    pub(super) fn accessible_name(&self, focused: bool) -> &str {
        if focused {
            &self.focused_name
        } else {
            &self.unfocused_name
        }
    }
}

/// The workspace a sidebar action opens, if it opens one.
pub(super) fn workspace_destination(action: &SidebarAction) -> Option<WorkspaceDestination> {
    match action {
        SidebarAction::ActivateRow(activation)
        | SidebarAction::ActivatePaletteWorkspace(activation)
            if activation.opens_workspace() =>
        {
            match activation.row() {
                sidebar::SelectionRow::Project(id) => Some(WorkspaceDestination::Folder(id)),
                sidebar::SelectionRow::Worktree(_, id) => Some(WorkspaceDestination::Worktree(id)),
                sidebar::SelectionRow::Channel(id) => Some(WorkspaceDestination::Channel(id)),
                sidebar::SelectionRow::Card(_) => None,
            }
        }
        SidebarAction::OpenRepository { project_id, .. } => {
            Some(WorkspaceDestination::Folder(*project_id))
        }
        SidebarAction::OpenWorktree { worktree_id, .. } => {
            Some(WorkspaceDestination::Worktree(*worktree_id))
        }
        SidebarAction::OpenChannel { channel_id } => {
            Some(WorkspaceDestination::Channel(*channel_id))
        }
        SidebarAction::OpenBot(id) => Some(WorkspaceDestination::Bot(*id)),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub(super) struct SourceControlMutation {
    pub(super) id: uuid::Uuid,
    pub(super) kind: MutationKind,
    /// The operation the worktree was in the middle of as this began.
    pub(super) during: Option<crate::repository::OperationKind>,
    pub(super) commit_revision: Option<u64>,
    pub(super) cancellation: CancellationToken,
    pub(super) wait: sidebar::MutationWait,
    pub(super) queue: super::index_changes::IndexQueue,
}

/// Focus that the pointer passing over a pane gave it. The person has not
/// chosen that pane, so it does not decide where a new pane opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HoverFocus {
    /// The pane holding focus because the pointer entered it.
    pub(super) card: CardId,
    /// The pane last focused by a click, a keystroke or a command, if any.
    pub(super) explicit: Option<CardId>,
    /// A field outside the strip, such as sidebar search, kept the keyboard
    /// when the pointer entered, so typing goes there rather than the pane.
    pub(super) keyboard_outside: bool,
    /// The pointer stayed on the pane for [`workspace_widget::HOVER_REST`]:
    /// it stopped there to read rather than passing over it, so the pane is
    /// where the person was when they leave by a shortcut. It is still not
    /// chosen: it is not read, nor where a new pane opens.
    pub(super) rested: bool,
    /// The pane to come back to while the pointer only passes over this one:
    /// the last one chosen or rested on.
    pub(super) remembered: Option<CardId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passive_card_runtimes_share_consistent_lifecycle_defaults() {
        let mut runtimes = [
            CardRuntime::Loading,
            CardRuntime::Completed,
            CardRuntime::Settings,
            CardRuntime::Accounts,
            CardRuntime::Automations,
            CardRuntime::Work,
        ];

        for runtime in &mut runtimes {
            let is_loading = matches!(runtime, CardRuntime::Loading);
            assert_eq!(runtime.set_visible(true), Ok(()));
            assert_eq!(runtime.set_visible(false), Ok(()));
            runtime.hide_departing();
            assert_eq!(runtime.hibernate(), Ok(()));
            if is_loading {
                assert!(runtime.hydrate(true).is_none());
            } else {
                assert_eq!(runtime.hydrate(true), Some(Ok(())));
            }
            assert_eq!(runtime.restart_blocker(), None);
            assert!(!runtime.blocks_navigation());
            assert!(!runtime.is_saving());
        }
    }
}
