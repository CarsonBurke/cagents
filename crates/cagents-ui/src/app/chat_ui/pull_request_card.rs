//! A pull request link's hover card: what the window holds of the pull
//! request, laid out to be read at a glance, and what can be done with it.
//!
//! The card reads top to bottom from what the link already said to what it
//! could not: the state as a chip, which pull request and when it last
//! changed, its whole title, who opened it from which branch into which,
//! then whether its checks pass, whether anyone approved it and whether it
//! merges, how large it is, and where in cagents it is checked out and who
//! is working there. A fact the window does not hold is left out rather than
//! guessed. Its actions open the pull request on GitHub, open a place it is
//! worked on, and copy its link.
//!
//! A reference to an issue opens the same card with what an issue has: its
//! state, number, title and author, and the same actions.

use super::*;
use crate::sidebar::{AttentionState, SidebarAction, attention_mark};
use crate::ui_controls::{
    ChecksSummary, Icon, ReferenceKind, ReferenceState, check_state_look, review_label, review_look,
};
use crate::work::{CheckOutcome, CheckState, IssueState, Relation};
use cosmic::theme;
use pull_request_links::{Card, Checks, Place};

/// The card's width wherever the window has room for it: wide enough for a
/// title of a line or two and a status row, narrow enough to stay beside
/// what it explains.
const CARD_WIDTH: f32 = 360.0;
/// The places listed before the rest are counted.
const PLACE_ROWS: usize = 4;
const GLYPH: u16 = design::LEADING_ICON_SIZE;

/// `card` as its hover card reads at `now_ms`.
pub(super) fn view(card: &Card, now_ms: u64) -> Element<'static, Message> {
    let mut sections: Vec<Element<'static, Message>> = vec![summary(card, now_ms)];
    if let Some(status) = status(card) {
        sections.push(status);
    }
    if let Some(places) = in_cagents(card) {
        sections.push(design::horizontal_rule());
        sections.push(places);
    }
    sections.push(design::horizontal_rule());
    sections.push(actions(card, now_ms));
    let content = widget::column::with_children(sections).spacing(space::S);
    widget::container(content)
        .padding(space::M)
        .width(Length::Fill)
        .max_width(CARD_WIDTH)
        .class(design::elevated())
        .into()
}

/// The chip, which pull request and when it changed, the title, and who
/// opened it from where.
fn summary(card: &Card, now_ms: u64) -> Element<'static, Message> {
    let mut heading = vec![
        state_chip(card.kind, card.state),
        design::caption(format!("{} #{}", card.repository, card.number))
            .class(theme::Text::Custom(design::muted_text))
            .wrapping(iced::widget::text::Wrapping::Glyph)
            .ellipsize(iced::widget::text::Ellipsize::End(
                iced::advanced::text::EllipsizeHeightLimit::Lines(1),
            ))
            .width(Length::Fill)
            .into(),
    ];
    if let Some(updated) = card.updated_at {
        heading.push(
            design::caption(format!("updated {}", crate::work_ui::ago(now_ms, updated)))
                .class(theme::Text::Custom(design::faint_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    let mut column = vec![
        widget::row::with_children(heading)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
    ];
    if let Some(title) = &card.title {
        column.push(
            design::body(title.clone())
                .font(design::title_font())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
        );
    }
    let branches = match (&card.head, &card.base) {
        (Some(head), Some(base)) => Some(format!("{head} \u{2192} {base}")),
        (Some(head), None) => Some(head.clone()),
        _ => None,
    };
    let byline = [card.author.clone(), branches]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    if !byline.is_empty() {
        column.push(
            design::caption(byline.join(" \u{b7} "))
                .class(theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
        );
    }
    widget::column::with_children(column)
        .spacing(space::XS)
        .into()
}

/// The word a state chip shows beside its glyph: only for the states that
/// share one, which the glyph alone cannot tell apart.
fn chip_word(state: ReferenceState) -> Option<&'static str> {
    matches!(
        state,
        ReferenceState::Issue(IssueState::NotPlanned | IssueState::Duplicate)
    )
    .then(|| state.label())
}

/// The state's glyph on a tint of its tone. The glyph says the state, as it
/// does on every list, and says it in words on hover and to assistive
/// technology; the chip shows a word only where two states share one glyph.
/// A link whose state the window does not hold shows only whether it is a
/// pull request or an issue, which its glyph says too.
fn state_chip(kind: ReferenceKind, state: Option<ReferenceState>) -> Element<'static, Message> {
    let tone = state.map_or(
        design::muted_icon_color as fn(&cosmic::Theme) -> iced::Color,
        ReferenceState::tone,
    );
    let word = state.and_then(chip_word);
    // A worded chip's caption says the state; naming its glyph too would
    // read it twice.
    let glyph = if word.is_some() {
        crate::ui_controls::reference_state_glyph(kind, state, design::COMPACT_ICON_SIZE)
    } else {
        crate::ui_controls::named_reference_state_glyph(kind, state, design::COMPACT_ICON_SIZE)
    };
    let mut children = vec![glyph];
    if let Some(word) = word {
        // Inked by the chip, in its state's tone.
        children.push(
            design::caption(word)
                .font(design::heading_font())
                .class(theme::Text::Default)
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    // A lone glyph sits in a square with room around it; a word widens the
    // chip around it.
    let (block, inline) = if children.len() > 1 {
        (space::XXS, space::S)
    } else {
        (space::XS, space::XS)
    };
    let chip = widget::row::with_children(children)
        .spacing(space::XS)
        .align_y(Alignment::Center);
    widget::container(chip)
        .padding([block, inline])
        .class(theme::Container::custom(move |theme| {
            let ink = tone(theme);
            widget::container::Style {
                text_color: Some(ink),
                background: Some(iced::Background::Color(iced::Color { a: 0.14, ..ink })),
                border: iced::Border {
                    radius: design::RADIUS_S.into(),
                    width: design::BORDER_WIDTH,
                    color: iced::Color { a: 0.32, ..ink },
                },
                ..Default::default()
            }
        }))
        .into()
}

/// A glyph in a tone beside words, as each status row reads.
fn status_row(
    icon: Icon,
    tone: fn(&cosmic::Theme) -> iced::Color,
    words: Element<'static, Message>,
) -> Element<'static, Message> {
    widget::row::with_children(vec![
        widget::icon(icon.handle())
            .size(GLYPH)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                iced::widget::svg::Style {
                    color: Some(tone(theme)),
                }
            })))
            .into(),
        words,
    ])
    .spacing(space::S)
    .align_y(Alignment::Center)
    .into()
}

fn words(text: impl Into<String>) -> Element<'static, Message> {
    design::caption(text.into())
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        .into()
}

fn check_state(outcome: CheckOutcome) -> CheckState {
    match outcome {
        CheckOutcome::Passing => CheckState::Passed,
        CheckOutcome::Pending => CheckState::Pending,
        CheckOutcome::Failing => CheckState::Failed,
        CheckOutcome::Cancelled => CheckState::Cancelled,
        CheckOutcome::Skipped => CheckState::Skipped,
    }
}

/// Checks, review, mergeability and size, each only where the window holds
/// it.
fn status(card: &Card) -> Option<Element<'static, Message>> {
    let mut rows = Vec::new();
    if let Some(checks) = &card.status.checks
        && let Some(outcome) = checks.outcome()
    {
        let (icon, tone) = check_state_look(check_state(outcome));
        let row = match checks {
            Checks::Counted { counts, failing } => {
                let summary = ChecksSummary::of_counts(*counts)
                    .map_or_else(String::new, |summary| summary.label);
                match failing {
                    // The one failing check is named, and opens its details.
                    Some(failing) => {
                        let name = design::caption(failing.name.clone())
                            .font(design::heading_font())
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph);
                        let name: Element<'static, Message> =
                            match failing.url.as_deref().and_then(|url| Url::parse(url).ok()) {
                                Some(url) => {
                                    widget::button::custom(name.class(theme::Text::Accent))
                                        .padding(0)
                                        .class(theme::Button::Link)
                                        .name(format!("Open the failing check {}", failing.name))
                                        .on_press(Message::PullRequestUi(
                                            pull_request_ui::Action::OpenCheck(url),
                                        ))
                                        .into()
                                }
                                None => name.into(),
                            };
                        widget::row::with_children(vec![
                            name,
                            words(format!("failing \u{b7} checks: {summary}")),
                        ])
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .into()
                    }
                    None => words(format!("Checks: {summary}")),
                }
            }
            Checks::Verdict(outcome) => words(match outcome {
                CheckOutcome::Passing => "Checks pass",
                CheckOutcome::Pending => "Checks running",
                CheckOutcome::Failing => "Checks failing",
                CheckOutcome::Cancelled => "Checks cancelled",
                CheckOutcome::Skipped => "Checks skipped",
            }),
        };
        rows.push(status_row(icon, tone, row));
    }
    if let Some(review) = card.status.review {
        let (icon, tone) = review_look(review);
        rows.push(status_row(icon, tone, words(review_label(review))));
    }
    if let Some(clean) = card.status.merges_cleanly {
        rows.push(if clean {
            status_row(
                Icon::Check,
                design::success_color,
                words("No conflicts with the base branch"),
            )
        } else {
            status_row(
                Icon::Warning,
                design::destructive_color,
                words("Conflicts with the base branch"),
            )
        });
    }
    if let Some(size) = card.size {
        let mut parts = vec![
            design::caption(format!("+{}", size.additions))
                .class(theme::Text::Custom(design::added_text))
                .into(),
            design::caption(format!("\u{2212}{}", size.deletions))
                .class(theme::Text::Custom(design::removed_text))
                .into(),
        ];
        if let Some(files) = size.files {
            parts.push(
                design::caption(format!(
                    "\u{b7} {files} {}",
                    if files == 1 { "file" } else { "files" }
                ))
                .class(theme::Text::Custom(design::muted_text))
                .into(),
            );
        }
        rows.push(status_row(
            Icon::Diff,
            design::muted_icon_color,
            widget::row::with_children(parts)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .into(),
        ));
    }
    (!rows.is_empty()).then(|| {
        widget::column::with_children(rows)
            .spacing(space::XS)
            .into()
    })
}

/// What this chat did to it, and where in cagents it is checked out with
/// who works there, as rows that open each.
fn in_cagents(card: &Card) -> Option<Element<'static, Message>> {
    let relation = card.relation.and_then(relation_words);
    if relation.is_none() && card.places.is_empty() {
        return None;
    }
    let mut rows = vec![
        design::caption("In cagents")
            .font(design::heading_font())
            .class(theme::Text::Custom(design::muted_text))
            .into(),
    ];
    if let Some(relation) = relation {
        rows.push(status_row(
            Icon::Chat,
            design::muted_icon_color,
            words(relation),
        ));
    }
    let mut listed = 0;
    let mut more = 0;
    for place in card.places.iter() {
        for row in place_rows(place) {
            if listed < PLACE_ROWS {
                rows.push(row);
                listed += 1;
            } else {
                more += 1;
            }
        }
    }
    if more > 0 {
        rows.push(
            design::caption(format!("and {more} more"))
                .class(theme::Text::Custom(design::faint_text))
                .into(),
        );
    }
    Some(
        widget::column::with_children(rows)
            .spacing(space::XXS)
            .into(),
    )
}

fn relation_words(relation: Relation) -> Option<&'static str> {
    Some(match relation {
        Relation::Created => "This chat opened it",
        Relation::Pushed => "This chat pushed to its branch",
        Relation::Edited => "This chat edited its branch",
        Relation::CheckedOut => "This chat checked out its branch",
        Relation::Updated => "This chat updated it",
        Relation::Reviewed => "This chat reviewed it",
        Relation::Mentioned => return None,
    })
}

/// A worktree with the branch checked out, then each channel and pane
/// working in it with what its agents are doing.
fn place_rows(place: &Place) -> Vec<Element<'static, Message>> {
    let mut rows = Vec::with_capacity(1 + place.channels.len() + place.panes.len());
    rows.push(place_row(
        Icon::Worktree,
        place.name.clone(),
        None,
        format!("Open the worktree {}", place.name),
        Message::Sidebar(SidebarAction::OpenWorktree {
            project_id: place.project,
            worktree_id: place.worktree,
            path: place.path.clone(),
        }),
    ));
    for channel in &place.channels {
        rows.push(place_row(
            Icon::Channel,
            channel.title.clone(),
            channel.attention.state(),
            format!("Open the channel {}", channel.title),
            Message::Sidebar(SidebarAction::OpenChannel {
                channel_id: channel.id,
            }),
        ));
    }
    for pane in &place.panes {
        rows.push(place_row(
            if pane.terminal {
                Icon::Terminal
            } else {
                Icon::Chat
            },
            pane.title.clone(),
            pane.attention.state(),
            format!("Open {}", pane.title),
            Message::Sidebar(SidebarAction::OpenCard { card: pane.card }),
        ));
    }
    rows
}

/// A row that opens a place, with its agents' state at its end.
fn place_row(
    icon: Icon,
    title: String,
    state: Option<AttentionState>,
    name: String,
    on_press: Message,
) -> Element<'static, Message> {
    let mut content = vec![
        widget::icon(icon.handle())
            .size(GLYPH)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                iced::widget::svg::Style {
                    color: Some(design::muted_icon_color(theme)),
                }
            })))
            .into(),
        design::caption(title)
            .wrapping(iced::widget::text::Wrapping::None)
            .ellipsize(iced::advanced::text::Ellipsize::End(
                iced::advanced::text::EllipsizeHeightLimit::Lines(1),
            ))
            .width(Length::Fill)
            .into(),
    ];
    if let Some(state) = state {
        content.push(attention_mark(state, GLYPH));
        content.push(
            design::caption(state.look().label)
                .class(theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    widget::button::custom(
        widget::row::with_children(content)
            .spacing(space::S)
            .align_y(Alignment::Center),
    )
    .name(name)
    .class(crate::ui_controls::control_style(false, None))
    .padding([space::XS, space::XS])
    .width(Length::Fill)
    .on_press(on_press)
    .into()
}

/// Open on GitHub, copy its link, and when what the card says was read.
fn actions(card: &Card, now_ms: u64) -> Element<'static, Message> {
    let mut row = Vec::new();
    if let Ok(url) = Url::parse(&card.address) {
        row.push(
            crate::ui_controls::button::primary("Open on GitHub")
                .icon(Icon::Open.handle())
                .on_press(Message::PullRequestUi(
                    pull_request_ui::Action::OpenInBrowser(url),
                ))
                .into(),
        );
    }
    row.push(
        crate::ui_controls::button::secondary("Copy link")
            .icon(Icon::Copy.handle())
            .on_press(Message::PullRequestUi(pull_request_ui::Action::Copy {
                text: card.address.clone(),
                notice: "Copied link".to_owned(),
            }))
            .into(),
    );
    row.push(
        iced::widget::Space::new()
            .width(Length::Fill)
            .height(0)
            .into(),
    );
    if let Some(read_at) = card.read_at {
        row.push(
            design::caption(format!("read {}", crate::work_ui::ago(now_ms, read_at)))
                .class(theme::Text::Custom(design::faint_text))
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    widget::row::with_children(row)
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::WorktreePullRequestState;

    /// The glyph says the state; the chip repeats it in a word only where two
    /// states draw the same glyph.
    #[test]
    fn a_chip_words_only_states_that_share_a_glyph() {
        for state in [
            WorktreePullRequestState::Open,
            WorktreePullRequestState::Draft,
            WorktreePullRequestState::Merged,
            WorktreePullRequestState::Closed,
        ] {
            assert_eq!(chip_word(ReferenceState::PullRequest(state)), None);
        }
        for state in [IssueState::Open, IssueState::Completed] {
            assert_eq!(chip_word(ReferenceState::Issue(state)), None);
        }
        assert_eq!(
            chip_word(ReferenceState::Issue(IssueState::NotPlanned)),
            Some("Not planned")
        );
        assert_eq!(
            chip_word(ReferenceState::Issue(IssueState::Duplicate)),
            Some("Duplicate")
        );
    }
}
