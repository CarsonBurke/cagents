//! A pane's inspector as vertical, collapsible sections.
//!
//! A chat pane's conversation is its inspector's subject, so it leads with
//! what that conversation produced: its Work, each pull request it worked on
//! and each worktree it edited, then the pull requests it only Mentioned.
//! Beneath them, one switch shows the changes or files of the work chosen
//! there, and its header names that work, so the changes shown never belong
//! to a worktree the reader has to guess at. An editor pane adds what its
//! language server found. Each section says how much it holds in its header,
//! so a collapsed one still reads at a glance.
//!
//! Which sections are expanded is the window's, so every pane's inspector
//! folds the same way.
//!
//! Expanded sections share the panel's height the way a stack of panes does:
//! the worktree's tree takes what is left, and the short lists take only the
//! rows they have. Collapsed sections stack directly beneath the one above
//! them. Sections are set apart by space rather than rules, as Projects'
//! are. Nothing loads or polls for a section that is collapsed.

use super::*;
use crate::ui_controls::CountTone;

/// One of the context inspector's sections, in the order they stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Section {
    /// The pull requests and worktrees the inspected conversation worked on.
    Work,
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WorkspaceView {
    /// Source control: what is uncommitted, what the branch changes, and its
    /// history.
    #[default]
    SourceControl,
    Files,
}

impl WorkspaceView {
    const fn label(self) -> &'static str {
        match self {
            Self::SourceControl => "Source control",
            Self::Files => "Files",
        }
    }

    const fn icon(self) -> Icon {
        match self {
            Self::SourceControl => Icon::Changes,
            Self::Files => Icon::Folder,
        }
    }
}

/// Which sections are expanded, and the workspace section's view. Kept with
/// the window, so the inspector reopens as it was left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Sections {
    #[serde(alias = "pull_requests")]
    work: bool,
    mentioned: bool,
    workspace: bool,
    problems: bool,
    locations: bool,
    pub workspace_view: WorkspaceView,
}

impl Default for Sections {
    /// What the conversation did leads, expanded. The worktree's own changes
    /// and files are a click away rather than a tall tree beneath it.
    fn default() -> Self {
        Self {
            work: true,
            mentioned: false,
            workspace: false,
            problems: true,
            locations: true,
            workspace_view: WorkspaceView::default(),
        }
    }
}

impl Sections {
    pub fn is_open(self, section: Section) -> bool {
        match section {
            Section::Work => self.work,
            Section::Mentioned => self.mentioned,
            Section::Workspace => self.workspace,
            Section::Problems => self.problems,
            Section::Locations => self.locations,
        }
    }

    pub fn set_open(&mut self, section: Section, open: bool) {
        *match section {
            Section::Work => &mut self.work,
            Section::Mentioned => &mut self.mentioned,
            Section::Workspace => &mut self.workspace,
            Section::Problems => &mut self.problems,
            Section::Locations => &mut self.locations,
        } = open;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Toggle(Section),
    /// Choose the workspace section's view, expanding it.
    Show(WorkspaceView),
}

/// How an expanded section's body takes the panel's height.
#[derive(Clone, Copy, PartialEq)]
enum Height {
    /// A share of the height the other sections leave; the body scrolls.
    Share,
    /// Its content's height when the panel has room for it. Where it has
    /// not, the lists keep at least their `floor`, past which they scroll,
    /// and the first of them grows into what the others leave.
    Content { content: f32, floor: f32 },
    /// Exactly this height, up to [`FIT_SHARE`] of the panel, past which it
    /// scrolls: a few status lines, which never grow into the room a list
    /// would.
    Fit { height: f32 },
}

/// The most of the panel a [`Height::Fit`] section takes, so unfolded
/// details leave the lists above them room.
const FIT_SHARE: f32 = 0.4;

/// The height a [`Height::Fit`] section asking for `height` takes in a
/// `panel` that tall.
fn fit_height(height: f32, panel: f32) -> f32 {
    height.min((FIT_SHARE * panel).max(design::DENSE_ROW_HEIGHT))
}

/// The rows the Work list keeps however short the panel is. Past them it
/// scrolls; the half row shows there is more.
const WORK_ROWS: f32 = 3.5;
/// The rows the Mentioned list keeps, as [`WORK_ROWS`].
const MENTIONED_ROWS: f32 = 2.5;

/// The least of the panel the lists leave a section that shares its height,
/// such as source control, however much they hold.
const SHARE_ROOM: f32 = 0.4;

/// A section header's height: a dense row and its padding. Every section,
/// expanded or not, has one.
const SECTION_HEADER_HEIGHT: f32 = design::DENSE_ROW_HEIGHT + 2.0 * space::XXS;

/// The space between an expanded section and the header after it, in place
/// of a rule. With the list's own padding above it and the header's below,
/// it reads as the gap between Projects' groups. Collapsed headers follow
/// one another without it, as rows of one list.
const SECTION_GAP: f32 = space::S;

/// The height a short list of two-line rows takes before it scrolls.
fn list_height(rows: f32) -> f32 {
    rows * (design::list::TWO_LINE_HEIGHT + space::XXS)
}

/// The heights of the open lists, in order, given the `room` the headers,
/// the fitted sections and any shared section leave them. Each list takes
/// its content's height when they all fit. Otherwise each keeps its floor,
/// or its content where that is shorter, and the first lists grow into what
/// is left, so the leading list scrolls least.
fn list_heights(room: f32, lists: &[(f32, f32)]) -> Vec<f32> {
    let floors: Vec<f32> = lists
        .iter()
        .map(|&(content, floor)| content.min(floor))
        .collect();
    let mut spare = (room - floors.iter().sum::<f32>()).max(0.0);
    lists
        .iter()
        .zip(floors)
        .map(|(&(content, _), floor)| {
            let grown = (content - floor).min(spare);
            spare -= grown;
            floor + grown
        })
        .collect()
}

/// A header's count and the tone of its badge, which says what kind of
/// count it is.
type Count = (String, crate::ui_controls::CountTone);

struct Pane<'a> {
    section: Section,
    title: Cow<'a, str>,
    count: Option<Count>,
    /// What the section is about, after its title: the work whose changes
    /// or files it shows, and its glyph.
    scope: Option<(widget::icon::Handle, String)>,
    /// Spoken after the title, for what the count and its tone mean.
    description: Option<String>,
    controls: Vec<Element<'a, Message>>,
    height: Height,
    body: Option<Element<'a, Message>>,
}

impl Cagents {
    /// Whether the workspace section is all `card`'s inspector can have: it
    /// follows no conversation's pull requests or worktrees. It is then shown
    /// rather than left as a lone collapsed header over an empty panel.
    /// This depends on the pane and the settings, never on what has loaded,
    /// so the section does not fold away when a list arrives. A chat that
    /// has listed no work yet keeps the reader's own choice for it, which
    /// may be a lone collapsed header, rather than one that changes when
    /// work arrives.
    fn workspace_alone(&self, card: CardId) -> bool {
        !self.tracks_work(card) && !self.tracks_mentions(card)
    }

    /// The height of the window beneath the header, above the status bar,
    /// which each pane and the inspector have: an estimate of the
    /// inspector's sections' height until they have been laid out, and
    /// what a chat pane gives a plan a share of.
    pub(super) fn body_height(&self) -> f32 {
        let status = if self.settings.show_status_bar {
            super::account_ui::STATUS_BAR_HEIGHT
        } else {
            0.0
        };
        self.window_height - design::HEADER_HEIGHT - design::BORDER_WIDTH - status
    }

    fn workspace_open(&self, card: CardId) -> bool {
        self.context_sections.is_open(Section::Workspace) || self.workspace_alone(card)
    }

    /// The workspace section's view while the inspector that draws source
    /// control and files has it expanded. A folder that is not a Git
    /// worktree has only its files.
    pub(super) fn workspace_view_shown(&self) -> Option<WorkspaceView> {
        let owner = self.pane_inspectors.source_control()?;
        self.workspace_open(owner).then(|| self.workspace_view())
    }

    pub(super) fn workspace_view(&self) -> WorkspaceView {
        if self.active_folder_scope() {
            WorkspaceView::Files
        } else {
            self.context_sections.workspace_view
        }
    }

    pub(super) fn handle_context_section(&mut self, action: Action) -> Task<Message> {
        let before = self.workspace_view_shown();
        match action {
            Action::Toggle(section) => {
                let open = !self.context_sections.is_open(section);
                self.context_sections.set_open(section, open);
            }
            Action::Show(view) => {
                if view == WorkspaceView::SourceControl && self.active_folder_scope() {
                    return Task::none();
                }
                self.context_sections.workspace_view = view;
                self.context_sections.set_open(Section::Workspace, true);
            }
        }
        let save = self.save_settings_task(false);
        // Files read untracked paths source control does not, so a newly
        // shown view reads the worktree again.
        let shown = self.workspace_view_shown();
        let reload = match self.sidebar_state.active_worktree().cloned() {
            Some(key) if shown.is_some() && shown != before => self.reload_source_control(&key),
            _ => Task::none(),
        };
        Task::batch([save, reload])
    }

    /// Expands `section` and opens `card`'s inspector, for a command that
    /// shows its result there.
    pub(super) fn reveal_context_section(
        &mut self,
        card: CardId,
        section: Section,
    ) -> Task<Message> {
        if !self.context_sections.is_open(section) {
            self.context_sections.set_open(section, true);
            // The same save as the inspector's, if it opens too.
            self.owe_projection(OwedProjection::full().saving_view());
        }
        self.set_pane_inspector_open(card, true)
    }

    /// `card`'s inspector's sections, in their fixed order. Work and
    /// Mentioned are present only while they have something to list, so
    /// their coming and going moves nothing else in the order.
    fn context_panes(&self, card: CardId, width: f32) -> Vec<Pane<'_>> {
        let mut panes = Vec::with_capacity(6);
        let work = self.work_summary(card);
        if self.work_shown(card, &work) {
            panes.push(self.work_pane(card, &work));
        }
        if self.mentions_shown(card, &work) {
            panes.push(self.mentioned_pane(card, &work));
        }
        panes.push(self.workspace_pane(card, width, work.scope.clone()));
        panes.extend(self.language_server_panes(card, width));
        panes
    }

    /// Which sections `card`'s inspector shows, in order, for tests.
    #[cfg(test)]
    pub(super) fn context_section_order(&self, card: CardId) -> Vec<Section> {
        self.context_panes(card, 400.0)
            .into_iter()
            .map(|pane| pane.section)
            .collect()
    }

    /// `card`'s inspector's sections, the first of whose headers ends with
    /// the inspector's toggle, which `toggle` draws at full size or, with
    /// `true`, at the compact size of a section header's controls.
    pub(super) fn context_sections_view<'a>(
        &'a self,
        card: CardId,
        width: f32,
        toggle: impl FnOnce(bool) -> Element<'a, Message>,
    ) -> Element<'a, Message> {
        let mut panes = self.context_panes(card, width);
        // What the pane's agent is doing leads, and carries the toggle; a
        // pane without it has the toggle on its first section's header, at
        // the size of the controls beside it.
        let activity = match self.inspector_activity(card) {
            Some(activity) => Some(activity(toggle(false))),
            None => {
                if let Some(first) = panes.first_mut() {
                    first.controls.push(
                        widget::container(toggle(true))
                            // The row supplies XXS between its existing
                            // controls. Leave a full standard gap before the
                            // inspector toggle.
                            .padding(Padding::ZERO.left(space::S - space::XXS))
                            .into(),
                    );
                }
                None
            }
        };
        let activity_height = activity.as_ref().map_or(0.0, |(_, height)| *height);
        let shared = panes
            .iter()
            .any(|pane| pane.body.is_some() && pane.height == Height::Share);
        let lists: Vec<(f32, f32)> = panes
            .iter()
            .filter_map(|pane| match (&pane.body, pane.height) {
                (Some(_), Height::Content { content, floor }) => Some((content, floor)),
                _ => None,
            })
            .collect();
        let panel = self
            .context_sections_height
            .unwrap_or_else(|| self.body_height())
            - activity_height;
        let fitted: f32 = panes
            .iter()
            .filter_map(|pane| match (&pane.body, pane.height) {
                (Some(_), Height::Fit { height }) => Some(fit_height(height, panel)),
                _ => None,
            })
            .sum();
        let gaps = panes
            .windows(2)
            .filter(|pair| pair[0].body.is_some())
            .count();
        let headers = panes.len() as f32 * SECTION_HEADER_HEIGHT + gaps as f32 * SECTION_GAP;
        let reserved = if shared { SHARE_ROOM * panel } else { 0.0 };
        let mut heights = list_heights(panel - headers - fitted - reserved, &lists).into_iter();
        let mut children: Vec<Element<'_, Message>> = Vec::with_capacity(panes.len() * 3 + 2);
        if let Some((activity, _)) = activity {
            children.push(activity);
        }
        let mut after_body = false;
        for pane in panes {
            if after_body {
                children.push(iced::widget::Space::new().height(SECTION_GAP).into());
            }
            let Pane {
                section,
                title,
                count,
                scope,
                description,
                controls,
                height,
                body,
            } = pane;
            let open = body.is_some();
            after_body = open;
            children.push(self.section_header(
                card,
                section,
                title,
                count,
                scope,
                description,
                controls,
                open,
            ));
            if let Some(body) = body {
                children.push(match height {
                    Height::Share => widget::container(body)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .into(),
                    // Its content's height, worked out rather than laid
                    // out, so the panel's room is shared before drawing.
                    Height::Content { content, .. } => widget::container(body)
                        .width(Length::Fill)
                        .height(heights.next().unwrap_or(content))
                        .into(),
                    Height::Fit { height } => widget::container(body)
                        .width(Length::Fill)
                        .height(fit_height(height, panel))
                        .into(),
                });
            }
        }
        // Sections stay stacked at the top rather than spreading over the
        // height none of them claims.
        if !shared {
            children.push(iced::widget::Space::new().height(Length::Fill).into());
        }
        // The banners beneath the workspace come and go, so the height the
        // sections have is measured rather than derived from the window.
        iced::widget::sensor(
            widget::column::with_children(children)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .on_resize(|size| Message::ContextSectionsMeasured(size.height))
        .into()
    }

    fn section_header<'a>(
        &self,
        card: CardId,
        section: Section,
        title: Cow<'a, str>,
        count: Option<Count>,
        scope: Option<(widget::icon::Handle, String)>,
        description: Option<String>,
        controls: Vec<Element<'a, Message>>,
        open: bool,
    ) -> Element<'a, Message> {
        // The workspace section shown because it is alone has nothing to
        // collapse into, so it draws no disclosure.
        let collapsible = !(section == Section::Workspace && self.workspace_alone(card));
        let mut name = if collapsible {
            format!(
                "{title} section, {}",
                if open { "expanded" } else { "collapsed" }
            )
        } else {
            format!("{title} section")
        };
        let mut label: Vec<Element<'a, Message>> = Vec::with_capacity(4);
        label.push(
            design::section_heading(title)
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
        if let Some((count, tone)) = count {
            name.push_str(", ");
            name.push_str(description.as_deref().unwrap_or(&count));
            label.push(crate::ui_controls::count_badge(count, tone));
        }
        if let Some((icon, scope)) = scope {
            name.push_str(", for ");
            name.push_str(&scope);
            label.push(
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(icon, design::COMPACT_ICON_SIZE),
                    crate::ui_controls::FadeText::caption(scope).into(),
                ])
                .spacing(space::XXS)
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .into(),
            );
        }
        // The disclosure sits in the list grid's icon column and the title
        // on its label column, so a section's name lines up with the names
        // of the rows beneath it.
        let disclosure: Element<'a, Message> = if collapsible {
            crate::ui_controls::passive_icon(
                if open {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                }
                .handle(),
                design::COMPACT_ICON_SIZE,
            )
        } else {
            iced::widget::Space::new().into()
        };
        let toggle = widget::button::custom(
            widget::row::with_children(vec![
                widget::container(disclosure)
                    .center_x(Length::Fixed(design::list::ICON))
                    .center_y(Length::Fill)
                    .into(),
                widget::container(
                    widget::row::with_children(label)
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .width(Length::Fill),
                )
                .center_y(Length::Fill)
                .into(),
            ])
            .spacing(design::list::GAP)
            .height(Length::Fill),
        )
        .name(name)
        .class(crate::ui_controls::control_style(false, None))
        .padding([0.0, design::list::INSET])
        .height(design::DENSE_ROW_HEIGHT)
        .width(Length::Fill)
        .on_press_maybe(
            (collapsible && !self.modal_is_open())
                .then_some(Message::ContextSection(Action::Toggle(section))),
        );
        let mut row = vec![toggle.into()];
        row.extend(controls);
        widget::container(
            widget::row::with_children(row)
                .spacing(space::XXS)
                .align_y(Alignment::Center)
                .width(Length::Fill),
        )
        .padding([space::XXS, design::list::GUTTER])
        .width(Length::Fill)
        .into()
    }

    /// `card`'s Work section, which [`Self::work_shown`] includes only once
    /// its conversation's list holds work.
    fn work_pane(&self, card: CardId, work: &pull_request_ui::WorkSummary) -> Pane<'_> {
        let open = self.context_sections.is_open(Section::Work);
        let count = work.count;
        Pane {
            section: Section::Work,
            title: "Work".into(),
            count: (count > 0).then(|| (count.to_string(), CountTone::Neutral)),
            scope: None,
            description: None,
            controls: Vec::new(),
            // Unfolding the shown work's details is asked for, so it makes
            // room for itself even where the rows after it then scroll.
            height: Height::Content {
                content: work.height.content + 2.0 * pull_request_ui::WORK_LIST_PADDING,
                floor: list_height(WORK_ROWS)
                    + work.height.expanded
                    + 2.0 * pull_request_ui::WORK_LIST_PADDING,
            },
            body: open.then(|| self.work_section(card, work)),
        }
    }

    /// `card`'s Mentioned section, which [`Self::mentions_shown`] includes
    /// only once its conversation names pull requests.
    fn mentioned_pane(&self, card: CardId, work: &pull_request_ui::WorkSummary) -> Pane<'_> {
        let open = self.context_sections.is_open(Section::Mentioned);
        let count = work.mentioned;
        Pane {
            section: Section::Mentioned,
            title: "Mentioned".into(),
            count: Some((count.to_string(), CountTone::Neutral)),
            scope: None,
            description: Some(format!(
                "{count} mentioned pull request{}",
                if count == 1 { "" } else { "s" }
            )),
            controls: Vec::new(),
            height: Height::Content {
                content: work.mentioned_height.content + 2.0 * pull_request_ui::WORK_LIST_PADDING,
                floor: list_height(MENTIONED_ROWS)
                    + work.mentioned_height.expanded
                    + 2.0 * pull_request_ui::WORK_LIST_PADDING,
            },
            body: open.then(|| self.mentioned_section(card, work)),
        }
    }

    fn workspace_pane(
        &self,
        card: CardId,
        width: f32,
        scope: pull_request_ui::WorkScope,
    ) -> Pane<'_> {
        let open = self.workspace_open(card);
        let view = self.workspace_view();
        let git = !self.active_folder_scope();
        // Only one inspector draws the window's source control and files;
        // another names its own worktree's changes and offers to show them.
        let owner = self.pane_shows_source_control(card);
        // Work this window cannot read has no changes to count; the panels'
        // figures would be the focused worktree's.
        let readable = matches!(
            scope,
            pull_request_ui::WorkScope::Focus | pull_request_ui::WorkScope::Worktree { .. }
        );
        let indicators = (git && readable).then(|| {
            if owner {
                self.context_rail_indicators()
            } else {
                self.pane_worktree_indicators(card, &scope)
            }
        });
        // Uncommitted changes are what source control lists; beside Files the
        // same figure would read as a number of files.
        let (count, description) = match indicators {
            Some(sidebar::WorktreeIndicators {
                dirty: Some(dirty),
                dirty_count: Some(count),
                ..
            }) if view == WorkspaceView::SourceControl => (
                Some((count.to_string(), CountTone::Neutral)),
                Some(dirty.to_owned()),
            ),
            _ => (None, None),
        };
        // One view is not a choice: a plain folder draws no switch.
        let controls = if git {
            vec![crate::ui_controls::segmented_controls(
                [WorkspaceView::SourceControl, WorkspaceView::Files]
                    .into_iter()
                    .map(|choice| {
                        crate::ui_controls::icon_button(
                            choice.icon(),
                            format!("Show {}", choice.label().to_lowercase()),
                        )
                        .compact()
                        .selected(open && view == choice)
                        .on_press_maybe(
                            (!self.modal_is_open())
                                .then_some(Message::ContextSection(Action::Show(choice))),
                        )
                        .into()
                    })
                    .collect(),
            )]
        } else {
            Vec::new()
        };
        // Open source control names its branch in its own first row, so the
        // header names the work only where nothing beneath does. A remote
        // device's panels show the device, not this work.
        let named_beneath = open && owner && readable && view == WorkspaceView::SourceControl;
        let header = (!named_beneath && !crate::device::is_remote())
            .then(|| {
                scope
                    .header()
                    .map(|(icon, label)| (icon, label.into_owned()))
            })
            .flatten();
        Pane {
            section: Section::Workspace,
            title: view.label().into(),
            count,
            scope: header,
            description,
            controls,
            height: Height::Share,
            body: open.then(|| match scope {
                pull_request_ui::WorkScope::Elsewhere {
                    repository,
                    number,
                    url,
                    ..
                } => self.elsewhere_body(repository, number, url),
                pull_request_ui::WorkScope::Unlisted { label } => self.unlisted_body(label),
                pull_request_ui::WorkScope::Removed(missing) => self.removed_body(&missing),
                _ if !owner => self.elsewhere_pane_body(card, view),
                _ => self.workspace_body(view, width),
            }),
        }
    }

    /// A pull request with no worktree here has no changes or files to show
    /// in this window, which says so rather than showing another worktree's.
    fn elsewhere_body(
        &self,
        repository: GitHubRepoKey,
        number: u64,
        url: Option<Url>,
    ) -> Element<'_, Message> {
        let mut actions: Vec<Element<'_, Message>> = Vec::with_capacity(1);
        if let Some(url) = url {
            actions.push(
                crate::ui_controls::button::secondary("Open pull request")
                    .icon(Icon::PopOut.handle())
                    .name(format!("Open #{number}"))
                    .on_press_maybe((!self.modal_is_open()).then(|| {
                        Message::PullRequestUi(pull_request_ui::Action::Open {
                            repository,
                            number,
                            url,
                        })
                    }))
                    .into(),
            );
        }
        let mut lines: Vec<Element<'_, Message>> = vec![
            design::heading(format!("#{number} isn't checked out here"))
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
            design::caption("Its changes show once a worktree in Projects is on its branch.")
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
        ];
        lines.extend(actions);
        widget::container(
            widget::column::with_children(lines)
                .spacing(space::S)
                .width(Length::Fill),
        )
        .padding(space::L)
        .width(Length::Fill)
        .into()
    }

    /// Another open inspector draws the window's source control and files,
    /// which this pane's shows once it is focused.
    fn elsewhere_pane_body(&self, card: CardId, view: WorkspaceView) -> Element<'_, Message> {
        widget::container(
            widget::column::with_children(vec![
                design::description(format!(
                    "{} show in one inspector at a time.",
                    match view {
                        WorkspaceView::SourceControl => "Changes",
                        WorkspaceView::Files => "Files",
                    }
                ))
                .into(),
                crate::ui_controls::button::secondary("Show here")
                    .name(match view {
                        WorkspaceView::SourceControl => "Show this pane's changes here",
                        WorkspaceView::Files => "Show this pane's files here",
                    })
                    .on_press_maybe((!self.modal_is_open()).then_some(Message::FocusCard(card)))
                    .into(),
            ])
            .spacing(space::S)
            .width(Length::Fill),
        )
        .padding(space::L)
        .width(Length::Fill)
        .into()
    }

    /// The indicators of the worktree `card`'s inspector speaks for when it
    /// does not draw source control: the work it shows, else its card's own.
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
        path.and_then(|path| self.sidebar_model.worktree_at(path))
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
                .id(widget::Id::new("inspector.missing-checkout.recreate"))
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
        widget::container(
            widget::column::with_children(body)
                .spacing(space::S)
                .width(Length::Fill),
        )
        .padding(space::L)
        .width(Length::Fill)
        .into()
    }

    /// A worktree Projects does not list: this window reads only those, so
    /// it says so rather than showing another worktree's changes.
    fn unlisted_body(&self, label: String) -> Element<'_, Message> {
        widget::container(
            widget::column::with_children(vec![
                design::heading(format!("{label} isn't in Projects"))
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
                design::caption("Its changes show once its project is open in Projects.")
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(space::S)
            .width(Length::Fill),
        )
        .padding(space::L)
        .width(Length::Fill)
        .into()
    }

    fn workspace_body(&self, view: WorkspaceView, width: f32) -> Element<'_, Message> {
        // A device's changes are read through its own Git and drawn as a
        // local worktree's are; its files are browsed in the device tools.
        if crate::device::is_remote() && view == WorkspaceView::Files {
            return self.device_files_body();
        }
        match view {
            WorkspaceView::Files => sidebar::file_panel(
                &self.sidebar_model,
                &self.sidebar_state,
                width,
                self.modal_is_open(),
            ),
            WorkspaceView::SourceControl => sidebar::git_panel(
                &self.sidebar_model,
                &self.sidebar_state,
                width,
                self.modal_is_open(),
            ),
        }
        .map(Message::Sidebar)
    }

    /// A remote device's files are browsed in the device tools rather than
    /// read through this computer's file list.
    fn device_files_body(&self) -> Element<'_, Message> {
        let path = self.active_workspace.as_ref();
        widget::container(
            widget::column::with_children(vec![
                crate::interaction::tooltip(
                    design::caption(
                        path.and_then(|path| path.file_name())
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "Device".into()),
                    )
                    .width(Length::Fill),
                    path.map(|path| path.display().to_string())
                        .unwrap_or_else(|| {
                            crate::device::selected()
                                .map(|device| device.name.clone())
                                .unwrap_or_default()
                        }),
                ),
                crate::ui_controls::button::secondary("Open files")
                    .icon(Icon::OpenFolder)
                    .name("Open device files")
                    .on_press_maybe((!self.modal_is_open()).then_some(Message::Device(
                        device_ui::Action::OpenIn {
                            path: path.cloned(),
                            panel: device_ui::Panel::Files,
                        },
                    )))
                    .into(),
            ])
            .spacing(space::M),
        )
        .padding(space::L)
        .width(Length::Fill)
        .into()
    }

    /// An editor pane's Problems and its definition or references results,
    /// when it has them.
    fn language_server_panes(&self, card: CardId, width: f32) -> Vec<Pane<'_>> {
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
                Some(crate::lsp::LspSeverity::Warning) => CountTone::Warning,
                _ => CountTone::Neutral,
            };
            panes.push(Pane {
                section: Section::Problems,
                title: "Problems".into(),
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
                // A section that only says how the server is doing is a
                // line or two, and its details about as tall as they read,
                // not a share of the panel; diagnostics scroll in a share.
                height: inspector::problems_status_height(card, lsp, width)
                    .map_or(Height::Share, |height| Height::Fit { height }),
                body: open
                    .then(|| inspector::problems_view(card, lsp).map(Message::ContextInspector)),
            });
        }
        if let Some((kind, locations)) = &lsp.attachment.results.locations {
            let open = self.context_sections.is_open(Section::Locations);
            panes.push(Pane {
                section: Section::Locations,
                title: inspector::locations_title(*kind).into(),
                // Folded, "0" is how the header says the request found none.
                count: Some((locations.len().to_string(), CountTone::Neutral)),
                scope: None,
                description: None,
                controls: vec![dismiss()],
                height: Height::Share,
                body: open.then(|| {
                    inspector::locations_view(card, *kind, locations).map(Message::ContextInspector)
                }),
            });
        }
        panes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_conversation_did_leads_and_the_worktree_tree_waits_to_be_asked_for() {
        let sections = Sections::default();
        for section in [Section::Work, Section::Problems, Section::Locations] {
            assert!(sections.is_open(section), "{section:?} starts collapsed");
        }
        assert!(!sections.is_open(Section::Workspace));
        assert!(
            !sections.is_open(Section::Mentioned),
            "mentions wait to be asked for"
        );
        assert_eq!(sections.workspace_view, WorkspaceView::SourceControl);
    }

    #[test]
    fn lists_take_their_content_and_only_a_short_panel_makes_them_scroll() {
        let work = (5.0 * 46.0, list_height(WORK_ROWS));
        let mentioned = (2.0 * 46.0, list_height(MENTIONED_ROWS));
        // Room for everything: every row shows, and nothing is stretched
        // past its rows, so the headers after them follow directly.
        assert_eq!(
            list_heights(800.0, &[work, mentioned]),
            [work.0, mentioned.0]
        );
        // A short list never takes more than it holds, even below its floor.
        assert_eq!(
            list_heights(800.0, &[(46.0, list_height(WORK_ROWS))]),
            [46.0]
        );
        // Too little room: each keeps its floor, or its content where that is
        // shorter, and the leading list grows into what is left.
        let room = work.1 + mentioned.0 + 20.0;
        assert_eq!(
            list_heights(room, &[work, mentioned]),
            [work.1 + 20.0, mentioned.0]
        );
        // No room at all: the floors hold and the lists scroll.
        assert_eq!(list_heights(0.0, &[work, mentioned]), [work.1, mentioned.0]);
    }

    #[test]
    fn each_section_toggles_alone() {
        for section in [
            Section::Work,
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
            assert_eq!(
                sections, before,
                "toggling {section:?} touched another section"
            );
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
    }

    #[test]
    fn a_workspace_section_with_nothing_above_it_is_shown_and_stays_shown() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.context_sections.set_open(Section::Workspace, false);
        // A closed inspector draws nothing.
        assert_eq!(app.workspace_view_shown(), None);
        app.open_pane_inspector_now(card);
        // Left collapsed, it would be one header over an empty panel.
        assert_eq!(
            app.workspace_view_shown(),
            Some(WorkspaceView::SourceControl)
        );
        let _ = app.update(Message::ContextSection(Action::Show(WorkspaceView::Files)));
        assert_eq!(app.workspace_view_shown(), Some(WorkspaceView::Files));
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
}
