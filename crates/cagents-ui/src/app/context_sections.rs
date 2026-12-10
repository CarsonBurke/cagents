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
//! The sections stack in a floating card, each at its content's height, so a
//! pane with little to show has a short card. Past the height the pane gives
//! it, the card scrolls as one beneath its toolbar. Nothing is pinned below
//! the sections: what a section offers, such as the commit box, scrolls with
//! it, so it never sits under another section. Sections are set apart by
//! space rather than rules, as Projects' are.
//! Nothing loads or polls for a section that is collapsed.

use super::*;
use crate::ui_controls::CountTone;

/// One of the context inspector's sections, in the order they stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Section {
    /// PROTOTYPE: the inspected conversation's subagents.
    Subagents,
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

/// PROTOTYPE: how a chat inspector's summary of its worktree's changes
/// opens them, chosen by `CAGENTS_INSPECTOR_CHANGES` so the layouts can be
/// compared on one build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangesLayout {
    /// `inline`: the summary folds the file list and commit box beneath it.
    Inline,
    /// `pane`: the summary's Review opens the first change's diff in an
    /// editor pane, whose inspector lists every change and commits them.
    Pane,
    /// `view`: the summary's Review turns the inspector into a changes view,
    /// with a way back.
    View,
}

pub fn changes_layout() -> ChangesLayout {
    static LAYOUT: std::sync::LazyLock<ChangesLayout> = std::sync::LazyLock::new(|| {
        // The evidence runner passes the app no environment of its own, so
        // a file in the home it runs with chooses too.
        let chosen = std::env::var("CAGENTS_INSPECTOR_CHANGES").ok().or_else(|| {
            let home = std::env::var_os("HOME")?;
            std::fs::read_to_string(Path::new(&home).join(".cagents-inspector-changes")).ok()
        });
        match chosen.as_deref().map(str::trim) {
            Some("pane") => ChangesLayout::Pane,
            Some("view") => ChangesLayout::View,
            _ => ChangesLayout::Inline,
        }
    });
    *LAYOUT
}

/// Which sections are expanded, and the workspace section's view. Kept with
/// the window, so the inspector reopens as it was left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Sections {
    subagents: bool,
    /// PROTOTYPE: whether the Subagents section lists finished children.
    pub subagents_finished: bool,
    #[serde(alias = "pull_requests")]
    work: bool,
    mentioned: bool,
    workspace: bool,
    problems: bool,
    locations: bool,
    pub workspace_view: WorkspaceView,
    /// PROTOTYPE: whether the inline summary shows its file list.
    pub changes_shown: bool,
    /// PROTOTYPE: whether the inspector is its changes view.
    #[serde(skip)]
    pub changes_view: bool,
}

impl Default for Sections {
    /// What the conversation did leads, expanded. The worktree's own changes
    /// and files are a click away rather than a tall tree beneath it.
    fn default() -> Self {
        Self {
            subagents: true,
            subagents_finished: false,
            work: true,
            mentioned: false,
            // A summary of the changes is a line or two, so it shows.
            workspace: true,
            problems: true,
            locations: true,
            workspace_view: WorkspaceView::default(),
            changes_shown: false,
            changes_view: false,
        }
    }
}

impl Sections {
    pub fn is_open(self, section: Section) -> bool {
        match section {
            Section::Subagents => self.subagents,
            Section::Work => self.work,
            Section::Mentioned => self.mentioned,
            Section::Workspace => self.workspace,
            Section::Problems => self.problems,
            Section::Locations => self.locations,
        }
    }

    pub fn set_open(&mut self, section: Section, open: bool) {
        *match section {
            Section::Subagents => &mut self.subagents,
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
    /// PROTOTYPE: show or hide the Subagents section's finished children.
    ToggleFinishedSubagents,
    /// PROTOTYPE: show or hide the inline summary's file list.
    ToggleChangesList,
    /// PROTOTYPE: turn the inspector into its changes view, or back.
    ChangesView(bool),
}

/// The space between an expanded section and the header after it, in place
/// of a rule. With the list's own padding above it and the header's below,
/// it reads as the gap between Projects' groups. Collapsed headers follow
/// one another without it, as rows of one list.
const SECTION_GAP: f32 = space::S;

/// A header's count and the tone of its badge, which says what kind of
/// count it is.
type Count = (String, crate::ui_controls::CountTone);

struct Pane<'a> {
    section: Section,
    title: Cow<'a, str>,
    /// More about the title, on hover: the branch's upstream and path.
    tip: Option<String>,
    /// What the section is spoken as where its title names something else:
    /// the view a branch-titled workspace section shows, with its branch.
    spoken: Option<String>,
    count: Option<Count>,
    /// What the section is about, after its title: the work whose changes
    /// or files it shows, and its glyph.
    scope: Option<(widget::icon::Handle, String)>,
    /// PROTOTYPE: a muted note after the count, such as what the Subagents
    /// section's children are doing.
    note: Option<String>,
    /// Spoken after the title, for what the count and its tone mean.
    description: Option<String>,
    controls: Vec<Element<'a, Message>>,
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
    /// which each pane and the inspector have: what a chat pane gives a
    /// plan a share of.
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
            Action::ToggleChangesList => {
                self.context_sections.changes_shown = !self.context_sections.changes_shown;
            }
            Action::ChangesView(shown) => {
                self.context_sections.changes_view = shown;
                return Task::none();
            }
            Action::ToggleFinishedSubagents => {
                self.context_sections.subagents_finished =
                    !self.context_sections.subagents_finished;
                return self.save_settings_task(false);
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
    fn context_panes(&self, card: CardId) -> Vec<Pane<'_>> {
        let mut panes = Vec::with_capacity(7);
        panes.extend(self.subagents_pane(card));
        let work = self.work_summary(card);
        // One worktree and no pull request is what the workspace section's
        // branch header already names; listing it above repeats it.
        if self.work_shown(card, &work) && !work.worktree_only {
            panes.push(self.work_pane(card, &work));
        }
        if self.mentions_shown(card, &work) {
            panes.push(self.mentioned_pane(card, &work));
        }
        // An editor pane's problems are about the code in front of the
        // reader, so they lead; the worktree's changes follow.
        let problems = self.language_server_panes(card);
        let editor = !problems.is_empty();
        if editor {
            panes.extend(problems);
            panes.push(self.workspace_pane(card, work.scope.clone()));
        } else {
            panes.push(self.workspace_pane(card, work.scope.clone()));
        }
        panes
    }

    /// Which sections `card`'s inspector shows, in order, for tests.
    #[cfg(test)]
    pub(super) fn context_section_order(&self, card: CardId) -> Vec<Section> {
        self.context_panes(card)
            .into_iter()
            .map(|pane| pane.section)
            .collect()
    }

    /// `card`'s inspector card: its toolbar, which ends with `toggle`, then
    /// its sections at their content's height, which scroll as one past the
    /// height the card is given.
    pub(super) fn context_card_view<'a>(
        &'a self,
        card: CardId,
        toggle: Element<'a, Message>,
    ) -> Element<'a, Message> {
        if let Some(view) = self.changes_view(card) {
            return widget::column::with_children(vec![self.inspector_toolbar(card, toggle), view])
                .width(Length::Fill)
                .into();
        }
        let panes = self.context_panes(card);
        let mut children: Vec<Element<'_, Message>> = Vec::with_capacity(panes.len() * 3);
        let mut after_body = false;
        for pane in panes {
            if after_body {
                children.push(iced::widget::Space::new().height(SECTION_GAP).into());
            }
            let Pane {
                section,
                title,
                tip,
                spoken,
                count,
                scope,
                note,
                description,
                controls,
                body,
            } = pane;
            let open = body.is_some();
            after_body = open;
            children.push(self.section_header(
                card,
                section,
                title,
                tip,
                spoken,
                count,
                scope,
                note,
                description,
                controls,
                open,
            ));
            if let Some(body) = body {
                children.push(widget::container(body).width(Length::Fill).into());
            }
        }
        // Arrow keys move between the card's rows, across its sections, and
        // the list that moves them reveals a row only through a scrollable
        // inside it.
        let sections = crate::interaction::overflow_fade_y(
            widget::scrollable(
                widget::column::with_children(children)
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
        );
        let sections = crate::interaction::keyboard_list(sections, true);
        widget::column::with_children(vec![self.inspector_toolbar(card, toggle), sections])
            .width(Length::Fill)
            .into()
    }

    /// The row heading `card`'s inspector card in place of a title: the
    /// pane's quick actions, then the inspector's toggle in the corner where
    /// it floats while the inspector is closed.
    fn inspector_toolbar<'a>(
        &'a self,
        card: CardId,
        toggle: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let mut row = self.inspector_toolbar_actions(card);
        row.push(iced::widget::Space::new().width(Length::Fill).into());
        row.push(toggle);
        widget::container(
            widget::row::with_children(row)
                .spacing(space::XXS)
                .align_y(Alignment::Center)
                .width(Length::Fill),
        )
        .padding(super::pane_inspector::CARD_PADDING)
        .width(Length::Fill)
        .into()
    }

    fn section_header<'a>(
        &self,
        card: CardId,
        section: Section,
        title: Cow<'a, str>,
        tip: Option<String>,
        spoken: Option<String>,
        count: Option<Count>,
        scope: Option<(widget::icon::Handle, String)>,
        note: Option<String>,
        description: Option<String>,
        controls: Vec<Element<'a, Message>>,
        open: bool,
    ) -> Element<'a, Message> {
        // The workspace section shown because it is alone has nothing to
        // collapse into, so it draws no disclosure.
        let collapsible = !(section == Section::Workspace && self.workspace_alone(card));
        let spoken = spoken.unwrap_or_else(|| title.to_string());
        let mut name = if collapsible {
            format!(
                "{spoken} section, {}",
                if open { "expanded" } else { "collapsed" }
            )
        } else {
            format!("{spoken} section")
        };
        let mut label: Vec<Element<'a, Message>> = Vec::with_capacity(4);
        let heading = design::section_heading(title).wrapping(iced::widget::text::Wrapping::None);
        label.push(match tip {
            Some(tip) => crate::interaction::tooltip(heading, tip),
            None => heading.into(),
        });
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
        if let Some(note) = note {
            label.push(
                crate::ui_controls::FadeText::caption(note)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fill)
                    .into(),
            );
        }
        // Mentioned is secondary to the work above it, so it folds to one
        // line that offers to show its pull requests, at its end.
        let trailing_fold = section == Section::Mentioned;
        if trailing_fold {
            label.push(iced::widget::Space::new().width(Length::Fill).into());
            label.push(
                widget::row::with_children(vec![
                    design::caption(if open { "Hide" } else { "Show" })
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                    crate::ui_controls::passive_icon(
                        if open {
                            Icon::ChevronDown
                        } else {
                            Icon::ChevronRight
                        }
                        .handle(),
                        design::COMPACT_ICON_SIZE,
                    ),
                ])
                .spacing(space::XXS)
                .align_y(Alignment::Center)
                .into(),
            );
        }
        // The disclosure sits in the list grid's icon column and the title
        // on its label column, so a section's name lines up with the names
        // of the rows beneath it.
        let disclosure: Element<'a, Message> = if collapsible && !trailing_fold {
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

    /// PROTOTYPE: `card`'s Subagents section, while its conversation has
    /// any. Its header counts them, toned by the most pressing, and says how
    /// many need the reader and how many work, so it reads folded.
    fn subagents_pane(&self, card: CardId) -> Option<Pane<'_>> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let summary = runtime.inspector_subagent_summary()?;
        let open = self.context_sections.is_open(Section::Subagents);
        let tone = if summary.failed() {
            CountTone::Danger
        } else if summary.pressing() {
            CountTone::Warning
        } else {
            CountTone::Neutral
        };
        Some(Pane {
            section: Section::Subagents,
            title: "Subagents".into(),
            tip: None,
            spoken: None,
            count: Some((summary.total.to_string(), tone)),
            scope: None,
            note: summary.note(),
            description: Some(summary.spoken()),
            controls: Vec::new(),
            body: open.then(|| {
                runtime.inspector_subagents(
                    !self.modal_is_open(),
                    self.context_sections.subagents_finished,
                    Message::ContextSection(Action::ToggleFinishedSubagents),
                )
            }),
        })
    }

    /// `card`'s Work section, which [`Self::work_shown`] includes only once
    /// its conversation's list holds work.
    fn work_pane(&self, card: CardId, work: &pull_request_ui::WorkSummary) -> Pane<'_> {
        let open = self.context_sections.is_open(Section::Work);
        let count = work.count;
        Pane {
            section: Section::Work,
            title: "Work".into(),
            tip: None,
            spoken: None,
            count: (count > 0).then(|| (count.to_string(), CountTone::Neutral)),
            scope: None,
            note: None,
            description: None,
            controls: Vec::new(),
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
            tip: None,
            spoken: None,
            count: Some((count.to_string(), CountTone::Neutral)),
            scope: None,
            note: None,
            description: Some(format!(
                "{count} mentioned pull request{}",
                if count == 1 { "" } else { "s" }
            )),
            controls: Vec::new(),
            body: open.then(|| self.mentioned_section(card, work)),
        }
    }

    fn workspace_pane(&self, card: CardId, scope: pull_request_ui::WorkScope) -> Pane<'_> {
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
        // The worktree this inspector shows heads its section by its branch,
        // with its controls on the header's row.
        let panel = (open && owner && readable).then(|| self.workspace_panel(view));
        let mut title: Cow<'_, str> = view.label().into();
        let mut tip = None;
        let mut spoken = None;
        let mut controls = controls;
        let mut body = None;
        let (mut count, mut description) = (count, description);
        // A chat's changes lead with a summary; an editor pane, where the
        // code is reviewed, lists them.
        let summary =
            self.chat_card(card) && view == WorkspaceView::SourceControl && panel.is_some() && git;
        let digest = summary.then(|| self.changes_digest(card)).flatten();
        if let Some(panel) = panel {
            if let Some((branch, about)) = panel.title {
                spoken = Some(format!("{title}, {branch}"));
                title = branch.into();
                tip = Some(about);
                // The Uncommitted pill beneath counts the changes.
                (count, description) = (None, None);
            }
            let mut leading: Vec<Element<'_, Message>> =
                Vec::with_capacity(panel.controls.len() + 1);
            if let Some(busy) = panel.busy {
                leading.push(crate::interaction::tooltip(
                    widget::container(crate::ui_controls::activity_spinner(
                        design::COMPACT_ICON_SIZE as f32,
                        design::accent_color,
                    ))
                    .center(design::COMPACT_CONTROL_SIZE),
                    busy,
                ));
            }
            // The summary says where the branch stands and offers its next
            // step, so the header's push and branch controls wait for the
            // list they act beside.
            let listed = digest.is_none()
                || (changes_layout() == ChangesLayout::Inline
                    && self.context_sections.changes_shown);
            if listed {
                leading.extend(
                    panel
                        .controls
                        .into_iter()
                        .map(|control| control.map(Message::Sidebar)),
                );
            }
            leading.append(&mut controls);
            controls = leading;
            let list: Option<Element<'_, Message>> =
                listed.then(|| panel.body.map(Message::Sidebar));
            let inner: Element<'_, Message> = match &digest {
                Some(digest) => {
                    let mut column = widget::column::with_capacity(2)
                        .spacing(space::XS)
                        .push(self.changes_summary(digest));
                    if let Some(list) = list {
                        column = column.push(list);
                    }
                    column.width(Length::Fill).into()
                }
                None => list.unwrap_or_else(|| iced::widget::Space::new().into()),
            };
            // Inset by the gutter the card's own rows keep, so its rows' icons
            // and highlights line up with them.
            body = Some(
                widget::container(inner)
                    .padding([0.0, design::list::GUTTER])
                    .width(Length::Fill)
                    .into(),
            );
        }
        // The header names the work only where the branch beneath does not.
        // A remote device's panels show the device, not this work.
        let header = (tip.is_none() && !crate::device::is_remote())
            .then(|| {
                scope
                    .header()
                    .map(|(icon, label)| (icon, label.into_owned()))
            })
            .flatten();
        let body = match body {
            Some(body) => Some(body),
            None => open.then(|| match scope {
                pull_request_ui::WorkScope::Elsewhere {
                    repository,
                    number,
                    url,
                    ..
                } => self.elsewhere_body(repository, number, url),
                pull_request_ui::WorkScope::Unlisted { label } => self.unlisted_body(label),
                pull_request_ui::WorkScope::Removed(missing) => self.removed_body(&missing),
                // This window's own worktree has its panel above.
                _ => self.elsewhere_pane_body(card, view),
            }),
        };
        Pane {
            section: Section::Workspace,
            title,
            tip,
            spoken,
            count,
            scope: header,
            note: None,
            description,
            controls,
            body,
        }
    }

    fn chat_card(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(_)))
    }

    /// PROTOTYPE: the bound worktree's changes, with the part `card`'s
    /// conversation made when it is a chat.
    fn changes_digest(&self, card: CardId) -> Option<sidebar::ChangesDigest> {
        let edited = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(
                runtime
                    .edited_paths()
                    .map(|path| lexical_normal(Path::new(path)))
                    .collect::<HashSet<PathBuf>>(),
            ),
            _ => None,
        };
        let check = |path: &Path| edited.as_ref().is_some_and(|edited| edited.contains(path));
        sidebar::changes_digest(
            &self.sidebar_model,
            &self.sidebar_state,
            edited.is_some().then_some(&check as &dyn Fn(&Path) -> bool),
        )
    }

    /// PROTOTYPE: the summary heading a chat's workspace section, with the
    /// action the chosen [`ChangesLayout`] gives it.
    fn changes_summary(&self, digest: &sidebar::ChangesDigest) -> Element<'_, Message> {
        let enabled = !self.modal_is_open();
        let layout = changes_layout();
        let review = match (layout, &digest.first) {
            (ChangesLayout::Pane, Some((area, path))) => Some((
                Cow::Borrowed("Review"),
                Message::Sidebar(sidebar::SidebarAction::OpenChange {
                    key: digest.key.clone(),
                    path: path.clone(),
                    area: *area,
                }),
            )),
            (ChangesLayout::View, Some(_)) => Some((
                Cow::Borrowed("Review"),
                Message::ContextSection(Action::ChangesView(true)),
            )),
            _ => None,
        };
        sidebar::changes_summary(
            digest,
            sidebar::SummaryActions {
                disclosure: (layout == ChangesLayout::Inline).then(|| {
                    (
                        self.context_sections.changes_shown,
                        Message::ContextSection(Action::ToggleChangesList),
                    )
                }),
                review,
                next: sidebar::next_step_control(
                    &self.sidebar_model,
                    &self.sidebar_state,
                    !enabled,
                )
                .map(|control| control.map(Message::Sidebar)),
                enabled,
            },
        )
    }

    /// PROTOTYPE: in the `view` layout, the inspector given over to its
    /// worktree's changes: a way back naming the branch, then the full list
    /// with its commit box.
    fn changes_view(&self, card: CardId) -> Option<Element<'_, Message>> {
        if changes_layout() != ChangesLayout::View
            || !self.context_sections.changes_view
            || !self.chat_card(card)
            || !self.pane_shows_source_control(card)
        {
            return None;
        }
        let panel = self.workspace_panel(WorkspaceView::SourceControl);
        let branch = panel.title.as_ref().map(|(branch, _)| branch.clone());
        let mut header: Vec<Element<'_, Message>> = vec![
            widget::button::custom(
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(
                        Icon::ChevronLeft.handle(),
                        design::COMPACT_ICON_SIZE,
                    ),
                    design::section_heading("Changes")
                        .wrapping(iced::widget::text::Wrapping::None)
                        .into(),
                    crate::ui_controls::FadeText::caption(branch.unwrap_or_default())
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .width(Length::Fill)
                        .into(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center),
            )
            .name("Back to the inspector")
            .class(crate::ui_controls::control_style(false, None))
            .padding([space::XXS, design::list::INSET])
            .height(design::DENSE_ROW_HEIGHT)
            .width(Length::Fill)
            .on_press_maybe(
                (!self.modal_is_open())
                    .then_some(Message::ContextSection(Action::ChangesView(false))),
            )
            .into(),
        ];
        header.extend(
            panel
                .controls
                .into_iter()
                .map(|control| control.map(Message::Sidebar)),
        );
        let body = crate::interaction::overflow_fade_y(
            widget::scrollable(
                widget::container(panel.body.map(Message::Sidebar))
                    .padding([0.0, design::list::GUTTER, space::XS, design::list::GUTTER])
                    .width(Length::Fill),
            )
            .id(super::pane_inspector::card_sections_id(card))
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .width(Length::Fill)
            .height(Length::Shrink),
            design::base,
        );
        Some(
            widget::column::with_children(vec![
                widget::container(
                    widget::row::with_children(header)
                        .spacing(space::XXS)
                        .align_y(Alignment::Center)
                        .width(Length::Fill),
                )
                .padding([space::XXS, design::list::GUTTER])
                .width(Length::Fill)
                .into(),
                crate::interaction::keyboard_list(body, true),
            ])
            .width(Length::Fill)
            .into(),
        )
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

    /// The source control or files of the worktree the window shows, as
    /// the inspector's card lays them out. A device's changes and files are
    /// read through its own daemon and Git, and drawn as a local worktree's are.
    fn workspace_panel(&self, view: WorkspaceView) -> sidebar::InspectorPanel<'_> {
        let panel = match view {
            WorkspaceView::Files => sidebar::files_inspector_panel,
            WorkspaceView::SourceControl => sidebar::git_inspector_panel,
        };
        panel(
            &self.sidebar_model,
            &self.sidebar_state,
            self.modal_is_open(),
        )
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
                Some(crate::lsp::LspSeverity::Warning) => CountTone::Warning,
                _ => CountTone::Neutral,
            };
            panes.push(Pane {
                section: Section::Problems,
                title: "Problems".into(),
                tip: None,
                spoken: None,
                count: (count > 0).then(|| (count.to_string(), tone)),
                scope: None,
                note: None,
                description: None,
                // A request's failure notice lingers until it is dismissed.
                controls: lsp
                    .notice
                    .as_ref()
                    .is_some_and(inspector::LspNotice::is_failure)
                    .then(dismiss)
                    .into_iter()
                    .collect(),
                body: open
                    .then(|| inspector::problems_view(card, lsp).map(Message::ContextInspector)),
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
                note: None,
                description: None,
                controls: vec![dismiss()],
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
    fn the_work_and_a_summary_of_its_changes_lead_and_the_file_list_waits_to_be_asked_for() {
        let sections = Sections::default();
        for section in [
            Section::Work,
            Section::Workspace,
            Section::Problems,
            Section::Locations,
        ] {
            assert!(sections.is_open(section), "{section:?} starts collapsed");
        }
        assert!(
            !sections.changes_shown,
            "the file list waits to be asked for"
        );
        assert!(
            !sections.is_open(Section::Mentioned),
            "mentions wait to be asked for"
        );
        assert_eq!(sections.workspace_view, WorkspaceView::SourceControl);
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

/// `path` with `.` and `..` folded away, as a conversation reports an edit
/// relative to where it ran; links are left alone.
fn lexical_normal(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    normal
}
