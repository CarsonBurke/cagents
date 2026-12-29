//! A pull request's description, which a review shows while none of its files
//! is open, and what an opening review goes on to from there.

use super::*;
use crate::{
    github_markdown::{self, Article},
    ui_controls::{CountTone, ViewTab},
};

/// The most files listed beneath a description; the side panel has them all.
const MOST_FILES: usize = 100;

/// What an opening review goes on to once its files are known, when it is not
/// to stay on the description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Landing {
    /// The file it was left on.
    LastFile,
    /// Its changes, at the first file not viewed yet.
    Changes,
}

/// What a review shows of its pull request while none of its files is open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Description,
    Checks,
    Conversation,
}

impl Page {
    const ALL: [Self; 3] = [Self::Description, Self::Checks, Self::Conversation];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Description => "Description",
            Self::Checks => "Checks",
            Self::Conversation => "Conversation",
        }
    }
}

pub(super) struct Description {
    shown: Page,
    article: Article,
    scroll: widget::Id,
    /// The page as what the keyboard scrolls.
    page: widget::Id,
    /// The box beneath it, where the pull request is answered.
    answer: widget::Id,
}

impl Description {
    /// Forgets the pull request it was about.
    pub(super) fn clear(&mut self) {
        self.article.clear();
        self.shown = Page::default();
        self.scroll = widget::Id::unique();
    }

    pub(super) fn name_after(&mut self, pull_request: &str) {
        self.scroll = widget::Id::new(format!("{pull_request}.description"));
    }

    /// An article for another text about the pull request, shown as this one
    /// is.
    pub(super) fn another(&self, theme: crate::settings::SyntaxTheme) -> Article {
        self.article.another(theme)
    }

    pub(super) fn restyle(&mut self, theme: crate::settings::SyntaxTheme) {
        self.article.restyle(theme);
    }
}

impl State {
    /// Has reviews open on their description, its sections `open` or else
    /// folded. Without it a review opens on the file it was left on.
    #[must_use]
    pub fn with_descriptions(mut self, open: bool) -> Self {
        self.description = Some(Description {
            shown: Page::default(),
            article: Article::new(self.syntax_theme, open),
            scroll: widget::Id::unique(),
            page: widget::Id::unique(),
            answer: widget::Id::unique(),
        });
        self
    }

    /// Has the pictures `read` finds in a pull request's repository shown in
    /// its description.
    #[must_use]
    pub fn with_pictures(mut self, read: github_markdown::ReadPicture) -> Self {
        if let Some(description) = &mut self.description {
            description.article.set_pictures(read);
        }
        self
    }

    /// Opens every section of every description this pane shows, or folds
    /// them.
    pub fn set_descriptions_open(&mut self, open: bool) {
        if let Some(description) = &mut self.description {
            description.article.set_open(open);
        }
        self.activity.set_open(open);
        self.issues.set_open(open);
    }

    /// Whether the pane shows the review's description, or another of its
    /// [`Page`]s, rather than a file, or is about to: its pull request may
    /// still be being looked up.
    pub fn shows_description(&self) -> bool {
        self.description.is_some() && self.is_open() && self.selected.is_none()
    }

    /// The page shown while no file is.
    pub fn shown_page(&self) -> Page {
        self.description
            .as_ref()
            .map_or_else(Page::default, |description| description.shown)
    }

    /// Shows `page` of the pull request open, from its start, or the
    /// conversation from its end, which is the latest of it.
    pub(super) fn show_page(&mut self, page: Page) -> ActionTask {
        use iced::widget::{operation, scrollable::RelativeOffset};

        let Some(description) = &mut self.description else {
            return ActionTask::none();
        };
        if std::mem::replace(&mut description.shown, page) == page {
            return ActionTask::none();
        }
        if page == Page::Conversation {
            return self.show_latest();
        }
        let start = operation::snap_to(description.scroll.clone(), RelativeOffset::START);
        ActionTask::batch([start, self.show_only_failure()])
    }

    /// Scrolls the conversation, where it shows, to its end.
    pub(super) fn show_latest(&self) -> ActionTask {
        match &self.description {
            Some(description) if description.shown == Page::Conversation => {
                iced::widget::operation::snap_to_end(description.scroll.clone())
            }
            _ => ActionTask::none(),
        }
    }

    /// The comment box, while it is on the page, takes text and has nothing
    /// open over it.
    pub fn answer_id(&self) -> Option<&widget::Id> {
        self.triage_id().filter(|_| self.can_write_comment())
    }

    /// The comment box, while it is on the page and has nothing open over it.
    /// Where a list is gone through it has the keyboard before it takes text.
    pub fn triage_id(&self) -> Option<&widget::Id> {
        let description = self.description.as_ref()?;
        (self.target.is_some() && self.shows_description() && !self.is_covered())
            .then_some(&description.answer)
    }

    /// Whether a popover or a question over the page has the keyboard.
    pub(super) fn is_covered(&self) -> bool {
        self.is_submitting_review()
            || self.more_menu_open()
            || self.existing_checkout_question().is_some()
    }

    /// Reads the open pull request's description, unless it already has.
    pub(super) fn describe(&mut self) -> ActionTask {
        let (Some(description), Some(target)) = (&mut self.description, &self.target) else {
            return ActionTask::none();
        };
        // A list can name a pull request without its description, which the
        // review then reads itself.
        let Some(body) = &target.pull_request.body else {
            return ActionTask::none();
        };
        description
            .article
            .show(body, Some(&target.repository), &target.worktree)
            .map(Action::Description)
    }

    /// Has the description's missing pictures looked for once more: the
    /// commit they are in may have been fetched since.
    pub(super) fn look_for_pictures_again(&mut self) {
        if let Some(description) = &mut self.description {
            description.article.look_again();
        }
    }

    /// Has the open pull request described as `text`, read at once, for tests
    /// that look at the result.
    #[cfg(any(test, feature = "test-support"))]
    pub fn describe_now(&mut self, text: &str) {
        let (Some(description), Some(target)) = (&mut self.description, &mut self.target) else {
            panic!("no pull request is open to describe");
        };
        Arc::make_mut(&mut target.pull_request).body = Some(text.into());
        description.article.show_now(text, Some(&target.repository));
    }

    pub(super) fn update_description(&mut self, action: github_markdown::Action) {
        if let Some(description) = &mut self.description
            && let Some(link) = description.article.update(action)
            && let Ok(url) = Url::parse(&link)
        {
            self.effects.push(Effect::OpenUrl(url));
        }
    }

    /// Whether what follows an open is about the pull request that opened,
    /// rather than one which a write under way kept open instead.
    pub fn is_on(&self, number: u64) -> bool {
        self.subject().is_some_and(|(_, open)| open == number)
    }

    pub(super) fn show_page_of(&mut self, number: u64, page: Page) -> ActionTask {
        if !self.is_on(number) {
            return ActionTask::none();
        }
        self.leave_file();
        self.show_page(page)
    }

    /// Shows no file, and goes on to none.
    pub(super) fn leave_file(&mut self) {
        self.landing = None;
        self.restore_selection = None;
        self.pages.wanted = None;
        self.pages.seek_unviewed = false;
        self.opening_waits = false;
        if self.selected.take().is_some() {
            self.effects.push(Effect::CloseFile);
            self.cache_dirty = true;
        }
    }

    /// Goes on to `landing`, now or once the files it needs are known.
    pub(super) fn go_on_to(&mut self, number: u64, landing: Landing) {
        if self.is_on(number) {
            self.landing = Some(landing);
            self.land();
        }
    }

    pub(super) fn land(&mut self) {
        match self.landing {
            None => {}
            Some(Landing::LastFile) => {
                if self.selected.is_none()
                    && let Some(path) = self.restore_selection.take()
                {
                    self.go_on_to_file(path);
                }
            }
            Some(Landing::Changes) => {
                let reading = self
                    .selected
                    .as_ref()
                    .and_then(|path| self.file_index(path))
                    .is_some_and(|index| !self.files[index].viewed);
                if reading {
                    self.landing = None;
                } else if !self.select_unviewed(0, Self::go_on_to_file)
                    && let Some(first) = self.rows.iter().find_map(|row| row.file)
                {
                    self.go_on_to_file(self.files[first].entry.path.clone());
                }
            }
        }
        // A cached review may lack the file or the marks. GitHub's answer has
        // them, or else there are none, unless its next page tells.
        if self.context.is_some() && !self.pages.seek_unviewed {
            self.landing = None;
        }
    }

    /// The review's [`Page`] shown, `width` wide, with the box to answer the
    /// pull request in at its foot. A description comes beneath `above`, and
    /// with `files` the changed files follow it, where the side panel is
    /// hidden.
    pub fn description_page<'a>(
        &'a self,
        above: Option<Element<'a, Action>>,
        width: f32,
        answering: Answering<'_>,
        files: bool,
    ) -> Element<'a, Action> {
        let Some(description) = &self.description else {
            return widget::Space::new().into();
        };
        let inner = width - 2.0 * space::XS;
        let (above, text) = match description.shown {
            Page::Description => (above, self.described(description, inner, files)),
            Page::Checks => (None, self.checks_page(answering.list.is_some())),
            Page::Conversation => (None, self.conversation_page(inner)),
        };
        let text = widget::container(text).padding([space::M, space::XS]);
        let answer = self
            .comment_box(description.answer.clone(), answering)
            .map(|answer| {
                widget::container(answer)
                    .width(Length::Fill)
                    .max_width(design::READABLE_MEASURE + 2.0 * space::S)
                    .padding([space::S, space::S + space::XS])
            });
        let page = crate::interaction::overflow_fade_y(
            widget::scrollable(
                widget::container(
                    widget::column::with_capacity(2)
                        .push_maybe(above)
                        .push(text)
                        .width(Length::Fill),
                )
                .padding(design::with_vertical_rail(Padding::ZERO)),
            )
            .id(description.scroll.clone())
            .class(cosmic::style::iced::Scrollable::Minimal)
            .width(Length::Fill)
            .height(Length::Fill),
            design::base,
        );
        let page = crate::ui_controls::keyboard_scroll::keyboard_page(
            page,
            description.page.clone(),
            description.shown.label(),
        );
        let answer_section = answer.map(|answer| {
            widget::column::with_capacity(2)
                .push(design::horizontal_rule())
                .push(answer)
                .width(Length::Fill)
        });
        widget::column::with_capacity(2)
            .push(page)
            .push_maybe(answer_section)
            .height(Length::Fill)
            .into()
    }

    /// The description on a page `width` wide.
    fn described<'a>(
        &'a self,
        description: &'a Description,
        width: f32,
        files: bool,
    ) -> Element<'a, Action> {
        let text: Element<'a, Action> = if description.article.is_blank() {
            widget::container(
                design::transcript("No description")
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            )
            .padding([0.0, space::S])
            .into()
        } else {
            description.article.view(width).map(Action::Description)
        };
        let mut text = widget::column::with_capacity(4)
            .push(self.facts())
            .push(text)
            .spacing(space::M);
        if description.article.leaves_out() {
            text = text.push(self.left_out());
        }
        if files {
            text = text.push_maybe(self.changed_files());
        }
        text.into()
    }

    pub(super) fn turn_description_page(&self, forward: bool) -> ActionTask {
        self.description
            .as_ref()
            .map_or_else(ActionTask::none, |shown| {
                crate::ui_controls::keyboard_scroll::turn_page(shown.scroll.clone(), forward)
            })
    }

    /// The files the pull request changes, each opening its diff.
    fn changed_files(&self) -> Option<Element<'_, Action>> {
        let more = self.files.len().saturating_sub(MOST_FILES);
        let rows = self.files.iter().take(MOST_FILES).map(|file| {
            let path = &file.entry.path;
            let name = path.display();
            let counts = line_change_counts(file.entry.added_lines, file.entry.removed_lines);
            button::custom(
                widget::row::with_capacity(3)
                    .push(
                        widget::container(crate::file_icon::icon(path.as_path()))
                            .center_x(Length::Fixed(ROW_ICON_WIDTH)),
                    )
                    .push(crate::ui_controls::file_label(name.to_string()).width(Length::Fill))
                    .push_maybe(
                        (!counts.is_empty()).then(|| crate::ui_controls::change_counts(&counts)),
                    )
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .height(Length::Fill),
            )
            .class(sidebar_button_style(false))
            .name(format!("Review {name}"))
            .padding([0.0, space::XS])
            .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
            .width(Length::Fill)
            .on_press(Action::SelectFile(path.clone()))
            .into()
        });
        let rows = widget::column::with_children(rows)
            .push_maybe((more > 0).then(|| {
                design::caption(format!("And {more} more"))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
            }))
            .max_width(design::READABLE_MEASURE + 2.0 * space::S);
        (!self.files.is_empty()).then(|| {
            widget::column::with_capacity(2)
                .push(widget::container(design::heading("Files")).padding([0.0, space::S]))
                .push(rows)
                .spacing(space::XS)
                .into()
        })
    }

    /// Says that a description is not all here, and leads to where it is.
    fn left_out(&self) -> Element<'_, Action> {
        let mut said = widget::row::with_capacity(2)
            .push(
                design::transcript("Parts written in HTML aren't shown.")
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            )
            .spacing(space::S)
            .align_y(Alignment::Center)
            .padding([0.0, space::S]);
        if let Some(target) = &self.target {
            said = said.push(
                crate::ui_controls::button::quiet("Open on GitHub")
                    .on_press(Action::OpenUrl(target.pull_request.url.clone())),
            );
        }
        said.wrap().into()
    }

    /// Opens or folds every section, where the description shown has any.
    pub fn description_control(&self, modal_open: bool) -> Option<Element<'_, Action>> {
        let open = self.sections_open()?;
        let (icon, label) = sections_label(open);
        Some(
            icon_button(icon, label)
                .on_press_maybe((!modal_open).then_some(Action::SetDescriptionsOpen(!open)))
                .into(),
        )
    }

    /// Whether every section of the description shown is open, where it has
    /// any that fold.
    pub(super) fn sections_open(&self) -> Option<bool> {
        let article = &self
            .description
            .as_ref()
            .filter(|shown| shown.shown == Page::Description && self.shows_description())?
            .article;
        article.has_folds().then(|| article.is_open())
    }

    /// The rows above a review's files that lead to its pages.
    pub(super) fn page_rows(&self, modal_open: bool) -> Option<Element<'_, Action>> {
        self.description.as_ref()?;
        let (_, number) = self.subject()?;
        let shown = self.selected.is_none().then(|| self.shown_page());
        let rows = Page::ALL.map(|page| {
            let (icon, mark) = match page {
                Page::Description => (plain_icon(Icon::TextFile), None),
                Page::Checks => match self.checks_mark() {
                    Some((Some(state), said)) => (
                        crate::ui_controls::check_state_glyph(state, said.clone(), ROW_ICON_SIZE),
                        Some(said),
                    ),
                    mark => (plain_icon(Icon::Check), mark.map(|(_, said)| said)),
                },
                Page::Conversation => {
                    let comments = self.comment_count();
                    let mark = (comments > 0).then(|| comments.to_string());
                    (plain_icon(Icon::Comment), mark)
                }
            };
            let label = page.label();
            let name = match &mark {
                Some(mark) => format!("{label}, {mark}"),
                None => label.to_owned(),
            };
            let selected = shown == Some(page);
            button::custom(
                widget::row::with_capacity(3)
                    .push(widget::container(icon).center_x(Length::Fixed(ROW_ICON_WIDTH)))
                    .push(crate::ui_controls::fade_text(label).width(Length::Fill))
                    .push_maybe(mark.map(|mark| {
                        design::caption(mark)
                            .class(cosmic::theme::Text::Custom(design::muted_text))
                            .wrapping(iced::widget::text::Wrapping::None)
                    }))
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .height(Length::Fill),
            )
            .class(sidebar_button_style(selected))
            .name(name)
            .selected(selected)
            .padding([0.0, space::XS])
            .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
            .width(Length::Fill)
            .on_press_maybe((!modal_open).then_some(Action::ShowPage(number, page)))
            .into()
        });
        Some(
            widget::container(widget::column::with_children(rows))
                .padding(design::with_vertical_rail(Padding::from([0.0, space::S])))
                .into(),
        )
    }

    /// The review's pages as tabs, for a pane whose side panel is hidden.
    pub fn page_tabs(&self, modal_open: bool) -> Option<Element<'_, Action>> {
        self.description.as_ref()?;
        let (_, number) = self.subject()?;
        let tabs = Page::ALL.map(|page| {
            let count = match page {
                Page::Description => None,
                Page::Checks => self.checks_mark().map(|(state, said)| {
                    let tone = if state == Some(crate::work::CheckState::Failed) {
                        CountTone::Danger
                    } else {
                        CountTone::Neutral
                    };
                    (said.into(), tone)
                }),
                Page::Conversation => Some(self.comment_count())
                    .filter(|count| *count > 0)
                    .map(|count| (count.to_string().into(), CountTone::Neutral)),
            };
            ViewTab {
                label: page.label().into(),
                description: page.label().into(),
                count,
                selected: page == self.shown_page(),
                id: None,
                on_press: (!modal_open).then_some(Action::ShowPage(number, page)),
            }
        });
        Some(crate::ui_controls::view_tabs(tabs.into(), true))
    }
}

fn plain_icon<'a>(icon: Icon) -> Element<'a, Action> {
    widget::icon(icon.into()).size(ROW_ICON_SIZE).into()
}

/// What pressing the control that turns every section does, by whether they
/// are `open`.
pub(super) fn sections_label(open: bool) -> (Icon, &'static str) {
    if open {
        (Icon::CollapseAll, "Collapse all sections")
    } else {
        (Icon::ExpandAll, "Expand all sections")
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        file_pages::PageAction,
        test_support::{self, entry, finish_load, loaded, path, remote_file, target},
        tests::{element_texts, press_named, settle},
    };
    use super::*;
    use crate::{
        github::PullRequestFilePage, repository::ChangeKind, shortcut_hints::EditorChords,
    };

    const LONG: &str =
        "Reads it once.\n\n## Testing\n\nRan it. Twice.\n\n```sh\nmise run test\n```";

    /// A pane that shows descriptions, folded.
    fn pane() -> State {
        test_support::state().0.with_descriptions(false)
    }

    /// Pull request 1 as its row lists it, opened.
    fn opened() -> State {
        let mut state = pane();
        drop(state.update(Action::Open(target(1))));
        state
    }

    /// Pull request 1 with `files`, each viewed or not.
    fn changes(files: &[(&str, bool)]) -> Loaded {
        loaded(
            files
                .iter()
                .map(|(file, _)| entry(file, ChangeKind::Modified))
                .collect(),
            files
                .iter()
                .map(|&(file, viewed)| remote_file(file, viewed))
                .collect(),
        )
    }

    /// Hands over the review this computer kept, left on `src/main.rs`.
    fn find_kept(state: &mut State) {
        state.cache_loading = true;
        drop(state.update(Action::Cached {
            generation: state.generation,
            result: Ok(Some(Arc::new(cache::fixture()))),
        }));
    }

    /// The files the pane was told to open since this was last asked.
    fn shown(state: &mut State) -> Vec<RepoPath> {
        state
            .take_effects()
            .into_iter()
            .filter_map(|effect| match effect {
                Effect::OpenFile { path, .. } => Some(path),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_review_opens_on_its_description_wherever_it_was_left() {
        let mut state = opened();
        assert!(state.shows_description(), "while it loads");
        find_kept(&mut state);
        assert!(state.shows_description());
        finish_load(
            &mut state,
            changes(&[("src/main.rs", true), ("z.rs", false)]),
        );
        assert!(state.shows_description());
        assert!(shown(&mut state).is_empty());
    }

    #[test]
    fn a_resumed_review_shows_the_file_it_was_left_on() {
        let mut state = opened();
        drop(state.update(Action::ResumeReview(1)));
        assert_eq!(state.selected, None, "its files aren't known yet");
        find_kept(&mut state);
        assert_eq!(state.selected, Some(path("src/main.rs")));

        // The row knows a commit that the review kept here doesn't have.
        let mut state = pane();
        let mut newer = target(1);
        Arc::make_mut(&mut newer.pull_request).head_ref_oid = "d".repeat(40);
        drop(state.update(Action::Open(newer)));
        drop(state.update(Action::ResumeReview(1)));
        find_kept(&mut state);
        assert_eq!(state.selected, None);
        finish_load(
            &mut state,
            changes(&[("a.rs", false), ("src/main.rs", false)]),
        );
        assert_eq!(state.selected, Some(path("src/main.rs")));
    }

    #[test]
    fn the_changes_start_at_the_first_file_not_viewed() {
        for (files, first) in [
            (
                &[("a.rs", true), ("b.rs", false), ("c.rs", false)][..],
                "b.rs",
            ),
            (&[("a.rs", true), ("b.rs", true)], "a.rs"),
        ] {
            let mut state = opened();
            drop(state.update(Action::ReviewChanges(1)));
            assert!(state.shows_description(), "until its files are known");
            finish_load(&mut state, changes(files));
            assert_eq!(state.selected, Some(path(first)));
            assert_eq!(shown(&mut state), [path(first)]);
        }
    }

    /// One that no list has is looked up by its number first, and what is
    /// asked of it meanwhile holds once it is found.
    #[test]
    fn a_pull_request_being_looked_up_has_the_descriptions_place() {
        let list = |state: &State| {
            press_named(
                || {
                    state.file_list(
                        false,
                        crate::repository_widget::CommentRoom::Shown,
                        &EditorChords::default(),
                    )
                },
                "Description",
            )
        };
        for (number, first) in [(1, Some("b.rs")), (2, None)] {
            let mut state = pane();
            drop(state.set_source(Some(ReviewSource {
                repository: target(1).repository,
                worktree: target(1).worktree,
            })));
            drop(state.update(Action::OpenNumber(1)));
            drop(state.update(Action::ReviewChanges(number)));
            assert!(state.shows_description() && state.target().is_none());
            assert_eq!(
                element_texts(state.opening_page(false, false).unwrap()),
                ["Loading #1"]
            );
            assert!(matches!(
                list(&state).as_deref(),
                Some([Action::ShowPage(1, Page::Description)])
            ));

            drop(state.update(Action::TargetLoaded {
                generation: state.generation,
                number: 1,
                result: Ok(target(1)),
            }));
            finish_load(&mut state, changes(&[("a.rs", true), ("b.rs", false)]));
            assert_eq!(state.selected, first.map(path));
        }
    }

    #[test]
    fn the_changes_of_an_open_review_go_on_where_it_is() {
        let mut state = opened();
        finish_load(
            &mut state,
            changes(&[("a.rs", false), ("b.rs", false), ("c.rs", true)]),
        );
        drop(state.update(Action::SelectFile(path("b.rs"))));
        drop(state.update(Action::ReviewChanges(1)));
        assert_eq!(state.selected, Some(path("b.rs")), "it isn't viewed yet");
        drop(state.update(Action::SelectFile(path("c.rs"))));
        drop(state.update(Action::ReviewChanges(1)));
        assert_eq!(state.selected, Some(path("a.rs")), "c.rs is viewed");

        for action in [
            Action::ShowDescription(2),
            Action::ReviewChanges(2),
            Action::ResumeReview(2),
        ] {
            drop(state.update(action));
            assert_eq!(state.selected, Some(path("a.rs")), "asked of another one");
        }
        drop(state.update(Action::ShowDescription(1)));
        assert!(state.shows_description());
        assert!(matches!(
            state.take_effects().last(),
            Some(Effect::CloseFile)
        ));
    }

    /// GitHub gives the marks of a large pull request a page at a time.
    #[test]
    fn the_changes_wait_for_the_marks_that_decide_where_they_start() {
        for moved_on in [false, true] {
            let mut state = opened();
            drop(state.update(Action::ReviewChanges(1)));
            let mut first = changes(&[("a.rs", true), ("b.rs", true), ("c.rs", false)]);
            let rest = first.files.files.split_off(1);
            first.next_file_cursor = Some("page-2".into());
            finish_load(&mut state, first);
            assert!(state.shows_description() && state.pages.loading);
            if moved_on {
                drop(state.update(Action::ShowDescription(1)));
            }
            let context = state.context.clone().expect("it has loaded");
            drop(state.update(Action::FilePage(PageAction::Loaded {
                generation: state.generation,
                load: state.load_generation,
                cursor: "page-2".into(),
                result: Ok(Arc::new(PullRequestFilePage {
                    files: rest,
                    next_cursor: None,
                    viewer: context.viewer,
                    pull_request_id: context.pull_request_id,
                    head_oid: context.head_oid,
                    base_oid: context.base_oid,
                })),
            })));
            assert_eq!(state.selected, (!moved_on).then(|| path("c.rs")));
        }
    }

    #[test]
    fn opening_the_review_that_is_open_keeps_its_place() {
        let mut state = opened();
        finish_load(&mut state, changes(&[("a.rs", false)]));
        drop(state.update(Action::SelectFile(path("a.rs"))));
        drop(state.take_effects());
        let generation = state.generation;

        let mut renamed = target(1);
        Arc::make_mut(&mut renamed.pull_request).title = "Another title".into();
        drop(state.update(Action::Open(renamed)));
        assert!(!state.refreshing);

        let mut newer = target(1);
        Arc::make_mut(&mut newer.pull_request).head_ref_oid = "d".repeat(40);
        drop(state.update(Action::Open(newer)));
        assert!(state.refreshing, "it has a commit the review doesn't");
        assert_eq!(state.generation, generation);
        assert_eq!(state.selected, Some(path("a.rs")));
        assert!(state.take_effects().is_empty());
    }

    /// Some lists name a pull request without its description.
    #[test]
    fn a_description_the_row_lacks_is_read_from_the_review_kept_here() {
        let mut state = pane();
        let mut bare = target(1);
        Arc::make_mut(&mut bare.pull_request).body = None;
        drop(state.update(Action::Open(bare)));
        let mut kept = cache::fixture();
        kept.pull_request.body = Some(LONG.into());
        state.adopt_cache(kept);
        let task = state.describe();
        settle(&mut state, task);
        assert!(
            press_named(
                || state.description_page(None, 900.0, Answering::default(), false),
                "Expand Testing"
            )
            .is_some()
        );
    }

    #[test]
    fn a_section_opens_where_it_is_pressed_and_a_link_leaves() {
        let mut state = opened();
        state.describe_now(LONG);
        let pressed = press_named(
            || state.description_page(None, 900.0, Answering::default(), false),
            "Expand Testing",
        );
        let Some([Action::Description(turn)]) = pressed.as_deref() else {
            panic!("a press opens the section: {pressed:?}");
        };
        drop(state.update(Action::Description(turn.clone())));
        assert!(
            press_named(
                || state.description_page(None, 900.0, Answering::default(), false),
                "Collapse Testing"
            )
            .is_some()
        );

        drop(state.take_effects());
        drop(
            state.update(Action::Description(github_markdown::Action::Open(
                "https://example.com/a".into(),
            ))),
        );
        assert!(matches!(
            state.take_effects().as_slice(),
            [Effect::OpenUrl(url)] if url.as_str() == "https://example.com/a"
        ));
    }

    #[test]
    fn a_description_scrolls_by_key_from_a_link_in_it_or_else_from_itself() {
        use crate::ui_controls::accessibility_probe::headless_renderer;
        use cosmic::iced::advanced::{
            clipboard, mouse,
            widget::{Operation, operation},
        };
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{
            Event, Rectangle, Size, Vector,
            keyboard::{self, key::Named},
        };

        /// Moves the keyboard to the first thing that Tab stops on, and keeps
        /// its ID.
        #[derive(Default)]
        struct FocusFirst(Option<widget::Id>);
        impl Operation for FocusFirst {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _bounds: Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if state.is_focus_stop() && self.0.is_none() {
                    self.0 = id.cloned();
                    state.focus();
                }
            }
        }
        /// How far down the scrollable with this ID is.
        struct Offset(widget::Id, Option<f32>);
        impl Operation for Offset {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn scrollable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: Rectangle,
                content: Rectangle,
                _translation: Vector,
                state: &mut dyn operation::Scrollable,
            ) {
                if id == Some(&self.0) {
                    self.1 = state
                        .absolute_offset(bounds, content)
                        .map(|offset| offset.y);
                }
            }
        }

        let mut state = opened();
        let paragraphs = "Reads it once.\n\n".repeat(60);
        let mut renderer = headless_renderer();
        // Whether Tab stops on the page itself, and how far down it is after
        // each of `keys`.
        let mut scrolled = |text: &str, keys: &[Named]| {
            state.describe_now(text);
            let description = state.description.as_ref().unwrap();
            let (page, scroll) = (description.page.clone(), description.scroll.clone());
            let mut ui = UserInterface::build(
                state.description_page(None, 900.0, Answering::default(), false),
                Size::new(900.0, 400.0),
                Cache::default(),
                &mut renderer,
            );
            let mut first = FocusFirst::default();
            ui.operate(&renderer, &mut first);
            let offsets: Vec<_> = keys
                .iter()
                .map(|key| {
                    let key = keyboard::Key::Named(*key);
                    let _ = ui.update(
                        &[Event::Keyboard(keyboard::Event::KeyPressed {
                            modified_key: key.clone(),
                            key,
                            physical_key: keyboard::key::Physical::Unidentified(
                                keyboard::key::NativeCode::Unidentified,
                            ),
                            location: keyboard::Location::Standard,
                            modifiers: keyboard::Modifiers::empty(),
                            text: None,
                            repeat: false,
                        })],
                        mouse::Cursor::Unavailable,
                        &mut renderer,
                        &mut clipboard::Null,
                        &mut Vec::new(),
                    );
                    let mut offset = Offset(scroll.clone(), None);
                    ui.operate(&renderer, &mut offset);
                    offset.1.expect("the page scrolls")
                })
                .collect();
            (first.0.as_ref() == Some(&page), offsets)
        };
        let linked = format!("See [the notes](https://example.com/a).\n\n{paragraphs}");
        for (text, itself) in [(&linked, false), (&paragraphs, true)] {
            let (page, offsets) = scrolled(text, &[Named::End, Named::Home]);
            assert_eq!(page, itself, "Tab stops on the page only without a link");
            assert!(offsets[0] > 0.0 && offsets[1] < f32::EPSILON, "{offsets:?}");
        }
        let (page, _) = scrolled("Reads it once.", &[]);
        assert!(!page, "all of it shows");
    }

    #[test]
    fn a_description_with_html_says_what_it_lacks_and_leads_to_it() {
        let mut state = opened();
        let github = |state: &State| {
            press_named(
                || state.description_page(None, 900.0, Answering::default(), false),
                "Open on GitHub",
            )
        };
        state.describe_now(LONG);
        assert!(github(&state).is_none(), "all of it is here");
        state.describe_now("<p>Reads it once.</p>");
        assert!(matches!(
            github(&state).as_deref(),
            Some([Action::OpenUrl(url)]) if *url == target(1).pull_request.url
        ));
    }

    #[test]
    fn one_press_opens_every_section_and_the_shell_can_remember_it() {
        let mut state = opened();
        state.describe_now("Reads it once.");
        assert!(state.description_control(false).is_none(), "nothing folds");
        state.describe_now(LONG);
        drop(state.take_effects());
        for (name, open) in [
            ("Expand all sections", true),
            ("Collapse all sections", false),
        ] {
            let control = || state.description_control(false).expect("a section folds");
            let pressed = press_named(control, name);
            assert!(matches!(
                pressed.as_deref(),
                Some([Action::SetDescriptionsOpen(asked)]) if *asked == open
            ));
            drop(state.update(Action::SetDescriptionsOpen(open)));
            assert_eq!(state.take_effects(), [Effect::DescriptionsOpen(open)]);
        }
        finish_load(&mut state, changes(&[("a.rs", false)]));
        drop(state.update(Action::SelectFile(path("a.rs"))));
        assert!(
            state.description_control(false).is_none(),
            "a file is on the page"
        );
    }

    #[test]
    fn the_description_comes_before_the_first_file() {
        let files = [("a.rs", false), ("b.rs", false)];
        let mut state = opened();
        finish_load(&mut state, changes(&files));
        for (step, selected) in [
            (Action::PreviousFile, None),
            (Action::NextFile, Some("a.rs")),
            (Action::NextFile, Some("b.rs")),
            (Action::PreviousFile, Some("a.rs")),
            (Action::PreviousFile, None),
        ] {
            drop(state.update(step));
            assert_eq!(state.selected, selected.map(path));
        }
        let pressed = press_named(
            || {
                state.file_list(
                    false,
                    crate::repository_widget::CommentRoom::Shown,
                    &EditorChords::default(),
                )
            },
            "Description",
        );
        assert!(matches!(
            pressed.as_deref(),
            Some([Action::ShowPage(1, Page::Description)])
        ));

        // A shell that shows none has no way to one either.
        let (mut state, _) = test_support::state();
        drop(state.update(Action::Open(target(1))));
        finish_load(&mut state, changes(&files));
        drop(state.update(Action::PreviousFile));
        assert_eq!(state.selected, Some(path("b.rs")), "the last one");
        let list = || {
            state.file_list(
                false,
                crate::repository_widget::CommentRoom::Shown,
                &EditorChords::default(),
            )
        };
        assert!(press_named(list, "Description").is_none());
    }
}
