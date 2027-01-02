//! What stands over a whole pull request or issue: its title with the room to
//! read it, where it stands, what acts on it, and the tabs that lead to its
//! pages.

use super::{description::Page, *};
use crate::ui_controls::{CountTone, ViewTab, badge};

/// The least width that leaves a pull request's title room beside what acts
/// on it.
const ACTIONS_BESIDE_TITLE: f32 = 520.0;
/// The least width of a page that has its details beside what is read.
const DETAILS_BESIDE_PAGE: f32 = 820.0;
const DETAILS_WIDTH: f32 = 208.0;
/// The room at either side of a page and what stands over it, which puts them
/// on the line that the icons of the file list beside them start on.
pub(super) const MARGIN: f32 = list::icon_x();

pub(super) struct Masthead<'a> {
    pub back: Element<'a, Action>,
    pub title: Cow<'a, str>,
    pub state: Option<(&'static str, design::Tone)>,
    /// What it is, in a quiet line after its state.
    pub said: String,
    pub actions: Element<'a, Action>,
    /// Whether they are beside the title, or else beneath it.
    pub beside: bool,
    /// What stands in its way, or is asked about it.
    pub notes: Vec<Element<'a, Action>>,
    pub tabs: Option<Element<'a, Action>>,
}

impl<'a> Masthead<'a> {
    pub fn view(self) -> Element<'a, Action> {
        let title = widget::container(
            design::title(self.title)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill),
        )
        // Its first line is level with the controls beside it.
        .padding(
            Padding::ZERO.top((design::SECONDARY_CONTROL_MIN_SIZE - design::line_title()) / 2.0),
        )
        .width(Length::Fill);
        let line = widget::row::with_capacity(2)
            .push_maybe(self.state.map(|(label, tone)| badge(label, tone)))
            .push(crate::interaction::tooltip(
                crate::ui_controls::FadeText::caption(self.said.clone())
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fill),
                self.said,
            ))
            .spacing(space::S)
            .align_y(Alignment::Center);
        let (level, beneath) = if self.beside {
            (Some(self.actions), None)
        } else {
            (None, Some(self.actions))
        };
        let top = widget::row::with_capacity(3)
            .push(self.back)
            .push(title)
            .push_maybe(level)
            .spacing(space::S)
            .align_y(Alignment::Start);
        // What follows the title starts where it does.
        let mut under = widget::column::with_capacity(3 + self.notes.len())
            .push(line)
            .push_maybe(beneath)
            .spacing(space::S)
            .width(Length::Fill);
        for note in self.notes {
            under = under.push(note);
        }
        widget::column::with_capacity(3)
            .push(top)
            .push(
                widget::container(under)
                    .padding(Padding::ZERO.left(design::SECONDARY_CONTROL_MIN_SIZE + space::S)),
            )
            // They start where the pages they lead to do.
            .push_maybe(
                self.tabs
                    .map(|tabs| widget::container(tabs).padding(Padding::ZERO.top(space::S))),
            )
            .spacing(space::XS)
            // Its actions end where those of a file's toolbar beneath do.
            .padding(Padding {
                top: space::M,
                right: design::TOOLBAR_INSET,
                bottom: space::M,
                left: MARGIN,
            })
            .width(Length::Fill)
            .into()
    }
}

/// How wide a page is in `width`, by whether its details are `beside` it
/// where there is the room.
pub(super) fn room(width: f32, beside: bool) -> f32 {
    let inner = width - 2.0 * MARGIN;
    let left = if beside && width >= DETAILS_BESIDE_PAGE {
        inner - DETAILS_WIDTH - space::XL
    } else {
        inner
    };
    left.clamp(0.0, design::READABLE_MEASURE + super::activity::GUTTER)
}

/// `page`, which is built for the width it gets, with `details` beside it
/// where `width` has the room for both. Without the room, the page is told so.
pub(super) fn with_details<'a>(
    width: f32,
    details: Option<Element<'a, Action>>,
    page: impl FnOnce(f32, bool) -> Element<'a, Action>,
) -> Element<'a, Action> {
    let details = details.filter(|_| width >= DETAILS_BESIDE_PAGE);
    let beside = details.is_some();
    let room = room(width, beside);
    widget::row::with_capacity(2)
        .push(widget::container(page(room, beside)).width(Length::Fixed(room)))
        .push_maybe(
            details.map(|details| widget::container(details).width(Length::Fixed(DETAILS_WIDTH))),
        )
        .spacing(space::XL)
        .padding([space::L, MARGIN])
        .into()
}

/// Named groups of facts, one beneath another. `None` when all are empty.
pub(super) fn details<'a>(
    groups: Vec<(&'static str, Vec<Element<'a, Action>>)>,
) -> Option<Element<'a, Action>> {
    let groups: Vec<_> = groups
        .into_iter()
        .filter(|(_, facts)| !facts.is_empty())
        .map(|(name, facts)| {
            widget::column::with_capacity(2)
                .push(super::activity::quiet_caption(name))
                .push(widget::column::with_children(facts).spacing(space::XS))
                .spacing(space::XS)
                .into()
        })
        .collect();
    (!groups.is_empty()).then(|| {
        widget::column::with_children(groups)
            .spacing(space::L)
            .width(Length::Fill)
            .into()
    })
}

impl State {
    /// What stands over the open pull request, whichever of its pages shows.
    pub fn page_header<'a>(
        &'a self,
        width: f32,
        modal_open: bool,
        preparing_checkout: bool,
    ) -> Element<'a, Action> {
        let Some((repository, number)) = self.subject() else {
            return widget::Space::new().into();
        };
        let pull_request = self.target.as_ref().map(|target| &*target.pull_request);
        let state = pull_request
            .and_then(WorktreePullRequestState::from_github)
            .map(|state| (state.label(), design::Tone::Themed(state.tone())));
        let (title, said) = match pull_request {
            Some(found) => {
                let mut said = format!("#{number}");
                if let Some(author) = &found.author {
                    said.push_str(&format!(" · {}", author.login));
                }
                said.push_str(&format!(
                    " · {} ← {}",
                    found.base_ref_name, found.head_ref_name
                ));
                (Cow::Borrowed(found.title.as_str()), said)
            }
            None => (
                Cow::Owned(format!("Pull request #{number}")),
                format!("{}/{}", repository.owner, repository.name),
            ),
        };
        let mut notes = Vec::new();
        notes.extend(self.cached_note());
        if !self.never_loaded() {
            notes.extend(self.merge_notes());
        }
        notes.extend(self.steward_note());
        notes.extend(self.existing_checkout_view(modal_open));
        let acts = pull_request.is_some() && !self.never_loaded();
        let beside = width >= ACTIONS_BESIDE_TITLE;
        // The spinner's room is where it sets none of the controls in.
        let (before, after) = if beside {
            (Some(self.reading_slot()), None)
        } else {
            (None, Some(self.reading_slot()))
        };
        let actions = widget::row::with_capacity(5)
            .push_maybe(before)
            .push_maybe(acts.then(|| self.merge_control(modal_open)).flatten())
            .push_maybe(acts.then(|| self.review_control(modal_open)))
            .push(self.header_controls(true, modal_open, preparing_checkout))
            .push_maybe(after)
            .spacing(space::S)
            .align_y(Alignment::Center);
        Masthead {
            back: self.back_control(modal_open),
            title,
            state,
            said,
            actions: actions.into(),
            beside,
            notes,
            tabs: self.page_tabs(modal_open),
        }
        .view()
    }

    /// The tabs that lead to the review's pages and to its files.
    fn page_tabs(&self, modal_open: bool) -> Option<Element<'_, Action>> {
        self.description.as_ref()?;
        let (_, number) = self.subject()?;
        let on_file = self.selected.is_some();
        let tab = |label: &'static str, count, selected, action: Option<Action>| ViewTab {
            label: label.into(),
            description: label.into(),
            count,
            selected,
            id: None,
            on_press: action.filter(|_| !modal_open),
        };
        let neutral =
            |count: usize| (count > 0).then(|| (Cow::from(count.to_string()), CountTone::Neutral));
        let checks = self.checks_mark().map(|(state, said)| {
            let tone = if state == Some(crate::work::CheckState::Failed) {
                CountTone::Danger
            } else {
                CountTone::Neutral
            };
            (Cow::from(said), tone)
        });
        let page = |page: Page, count| {
            tab(
                page.label(),
                count,
                !on_file && page == self.shown_page(),
                Some(Action::ShowPage(number, page)),
            )
        };
        Some(crate::ui_controls::view_tabs(
            vec![
                page(Page::Conversation, neutral(self.comment_count())),
                page(Page::Checks, checks),
                tab(
                    "Files",
                    neutral(self.files.len()),
                    on_file,
                    (!self.files.is_empty()).then_some(Action::ReviewChanges(number)),
                ),
            ],
            false,
        ))
    }
}
