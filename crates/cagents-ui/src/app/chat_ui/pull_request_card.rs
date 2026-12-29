//! A pull request link's hover card: what the window holds of the pull
//! request, laid out to be read at a glance, and what can be done with it.
//!
//! The card leads with the pull request's bare state glyph (no tinted box, so
//! it keeps full contrast on dark and light surfaces), its title, and compact
//! icon actions to open it or copy its link. Beneath the title sit
//! its repository, number and last-updated time, who opened it and its
//! branches, then whether its checks pass, whether anyone approved it, whether
//! it merges cleanly, its diff size and file count, and where in cagents it is
//! checked out and who is working there. A fact the window does not hold is
//! left out rather than guessed.
//!
//! A reference to an issue opens the same card with what an issue has: its
//! state, title, number and author, and the same compact icon actions.

use super::*;
use crate::sidebar::{AttentionState, SidebarAction, attention_mark};
use crate::ui_controls::{
    ChecksSummary, Icon, ReferenceKind, ReferenceState, check_state_look, review_label, review_look,
};
use crate::work::{CheckOutcome, CheckState, IssueState, Relation};
use cosmic::theme;
use pull_request_links::{Card, Checks, Place, Size};

/// The card's width wherever the window has room for it: wide enough for a
/// title of a line or two beside its compact icon actions and a status row,
/// narrow enough to stay beside what it explains.
const CARD_WIDTH: f32 = 380.0;
/// The places listed before the rest are counted.
const PLACE_ROWS: usize = 4;
const GLYPH: u16 = design::LEADING_ICON_SIZE;

/// The name of a control on the card, by which it keeps the keyboard, and a
/// press under way, while facts that arrive move it.
fn control_id(name: impl std::fmt::Display) -> widget::Id {
    widget::Id::new(format!("pull-request-card-{name}"))
}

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
    let content = widget::column::with_children(sections).spacing(space::S);
    widget::container(content)
        .padding(space::M)
        .width(Length::Fill)
        .max_width(CARD_WIDTH)
        .class(design::elevated())
        .into()
}

fn card_title(card: &Card) -> Option<&str> {
    card.title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
}

/// Title-first header with bare state glyph and compact icon actions, followed
/// by muted repository/number/updated metadata and author/branches byline.
fn summary(card: &Card, now_ms: u64) -> Element<'static, Message> {
    let reference = format!("{} #{}", card.repository, card.number);
    let heading_text = card_title(card)
        .map(str::to_owned)
        .unwrap_or_else(|| reference.clone());

    let state_icon = widget::container(crate::ui_controls::named_reference_state_glyph(
        card.kind,
        card.state,
        design::ROW_ICON_SIZE,
    ))
    .padding(iced::Padding {
        top: 2.0,
        ..Default::default()
    });

    let title = design::body(heading_text)
        .font(design::title_font())
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill);

    let header = widget::row::with_children(vec![state_icon.into(), title.into(), actions(card)])
        .spacing(space::S)
        .align_y(Alignment::Start);

    let mut column: Vec<Element<'static, Message>> = vec![header.into()];

    if let Some(meta) = meta_line(card, now_ms) {
        column.push(
            design::caption(meta)
                .class(theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
        );
    }

    if let Some(byline) = byline_text(card) {
        column.push(
            design::caption(byline)
                .class(theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
        );
    }

    widget::column::with_children(column)
        .spacing(space::XS)
        .into()
}

/// Muted line beneath the title: `owner/repo #123 · updated 7 hours ago`,
/// plus a disambiguating word only for issue states that share a glyph.
fn meta_line(card: &Card, now_ms: u64) -> Option<String> {
    let mut parts = Vec::with_capacity(3);
    if card_title(card).is_some() {
        parts.push(format!("{} #{}", card.repository, card.number));
    }
    if let Some(state @ ReferenceState::Issue(IssueState::NotPlanned | IssueState::Duplicate)) =
        card.state
    {
        parts.push(state.label().to_owned());
    }
    if let Some(updated) = card.updated_at {
        parts.push(format!("updated {}", crate::work_ui::ago(now_ms, updated)));
    }
    (!parts.is_empty()).then(|| parts.join(" \u{b7} "))
}

/// Author and branch pair beneath the metadata line, when known.
fn byline_text(card: &Card) -> Option<String> {
    let branches = match (&card.head, &card.base) {
        (Some(head), Some(base)) => Some(format!("{head} \u{2192} {base}")),
        (Some(head), None) => Some(head.clone()),
        _ => None,
    };
    let parts = [card.author.clone(), branches]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join(" \u{b7} "))
}

/// Compact icon actions for opening the pull request or issue and copying the link.
fn actions(card: &Card) -> Element<'static, Message> {
    let mut buttons: Vec<Element<'static, Message>> = Vec::with_capacity(2);
    if let Ok(url) = Url::parse(&card.address) {
        let (label, action) = match (
            card.kind,
            crate::github_identity::PullRequestKey::from_url(&card.address),
        ) {
            (ReferenceKind::PullRequest, Ok(key)) => (
                "Open pull request",
                pull_request_ui::Action::Open {
                    repository: key.repository,
                    number: key.number,
                    url,
                    changes: false,
                },
            ),
            _ => (
                "Open on GitHub",
                pull_request_ui::Action::OpenInBrowser(url),
            ),
        };
        buttons.push(
            crate::ui_controls::icon_button(Icon::PopOut, label)
                .id(control_id("open"))
                .compact()
                .on_press(Message::PullRequestUi(action))
                .into(),
        );
    }
    buttons.push(
        crate::ui_controls::icon_button(Icon::Copy, "Copy link")
            .id(control_id("copy"))
            .compact()
            .on_press(Message::PullRequestUi(pull_request_ui::Action::Copy {
                text: card.address.clone(),
                notice: "Copied link".to_owned(),
            }))
            .into(),
    );
    widget::row::with_children(buttons)
        .spacing(space::XXS)
        .align_y(Alignment::Center)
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

fn grouped_count(count: u64) -> String {
    let digits = count.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (len - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn diff_files_label(files: u64) -> String {
    format!(
        "\u{b7} {} {}",
        grouped_count(files),
        if files == 1 { "file" } else { "files" }
    )
}

fn diff_stat_parts(size: Size) -> (String, String, Option<String>) {
    (
        format!("+{}", grouped_count(size.additions)),
        format!("\u{2212}{}", grouped_count(size.deletions)),
        size.files.map(diff_files_label),
    )
}

/// Checks, review, mergeability and diff stat, each only where the window holds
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
                                        .id(control_id("check"))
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
                words("No merge conflicts"),
            )
        } else {
            status_row(
                Icon::Warning,
                design::destructive_color,
                words("Merge conflicts"),
            )
        });
    }
    if let Some(size) = card.size {
        let (added, removed, files) = diff_stat_parts(size);
        let mut parts = vec![
            design::caption(added)
                .wrapping(iced::widget::text::Wrapping::None)
                .class(theme::Text::Custom(design::added_text))
                .into(),
            design::caption(removed)
                .wrapping(iced::widget::text::Wrapping::None)
                .class(theme::Text::Custom(design::removed_text))
                .into(),
        ];
        if let Some(files) = files {
            parts.push(
                design::caption(files)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .class(theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        rows.push(status_row(
            Icon::Changes,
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
    let relation = card
        .relation
        .and_then(|relation| relation_words(relation, card.by_agent));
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

/// What the chat, or an agent of its, did to a pull request.
pub(in crate::app) fn relation_words(relation: Relation, by_agent: bool) -> Option<String> {
    let did = match relation {
        Relation::Created => "opened it",
        Relation::Pushed => "pushed to its branch",
        Relation::Edited => "edited its branch",
        Relation::CheckedOut => "checked out its branch",
        Relation::Updated => "updated it",
        Relation::Reviewed => "reviewed it",
        Relation::Mentioned => return None,
    };
    let who = if by_agent {
        "An agent of this chat"
    } else {
        "This chat"
    };
    Some(format!("{who} {did}"))
}

/// A worktree with the branch checked out, then each channel and pane
/// working in it with what its agents are doing.
fn place_rows(place: &Place) -> Vec<Element<'static, Message>> {
    let mut rows = Vec::with_capacity(1 + place.channels.len() + place.panes.len());
    let worktree = place.worktree;
    rows.push(place_row(
        control_id(worktree),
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
            // A channel may work in several of the worktrees.
            control_id(format_args!("{worktree}-{}", channel.id)),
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
            control_id(format_args!("{worktree}-{}", pane.card)),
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
    id: widget::Id,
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
        crate::ui_controls::FadeText::caption(title)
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
    .id(id)
    .name(name)
    .class(crate::ui_controls::control_style(false, None))
    .padding([space::XS, space::XS])
    .width(Length::Fill)
    .on_press(on_press)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CardId, ChannelId, ProjectId, WorktreeId};
    use crate::sidebar::AttentionSummary;
    use crate::ui_controls::WorktreePullRequestState;
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use crate::work::Review;
    use iced::advanced::layout::{Layout, Limits};
    use iced::advanced::mouse;
    use iced::advanced::widget::Tree;
    use pull_request_links::{PlaceChannel, PlacePane, Status};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn sample_card() -> Card {
        Card {
            kind: ReferenceKind::PullRequest,
            repository: "acme/widgets".into(),
            number: 17539,
            address: "https://github.com/acme/widgets/pull/17539".into(),
            title: Some("feat(b2b): list Instagram accounts under the same sign-in".into()),
            state: Some(ReferenceState::PullRequest(WorktreePullRequestState::Open)),
            author: Some("alice".into()),
            head: Some("feat/b2b-accounts".into()),
            base: Some("main".into()),
            updated_at: Some(1_000),
            status: Status {
                checks: Some(Checks::Counted {
                    counts: crate::work::Checks {
                        passed: 4,
                        ..Default::default()
                    },
                    failing: None,
                }),
                review: Some(Review::Approved),
                merges_cleanly: Some(true),
            },
            size: Some(Size {
                additions: 1133,
                deletions: 140,
                files: Some(12),
            }),
            read_at: Some(1_000),
            relation: Some(Relation::Pushed),
            by_agent: false,
            places: Arc::from([Place {
                project: ProjectId::new(),
                worktree: WorktreeId::new(),
                path: PathBuf::from("/w/widgets/b2b"),
                name: "feat/b2b-accounts".into(),
                channels: vec![PlaceChannel {
                    id: ChannelId::new(),
                    title: "B2B sync".into(),
                    attention: AttentionSummary {
                        working: 1,
                        ..Default::default()
                    },
                    chats: 1,
                }],
                panes: vec![PlacePane {
                    card: CardId::new(),
                    title: "Claude review".into(),
                    attention: AttentionSummary::default(),
                    terminal: false,
                }],
            }]),
        }
    }

    fn accessible_texts(card: &Card, now_ms: u64) -> Vec<String> {
        let mut element = view(card, now_ms);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &headless_renderer(),
            &Limits::new(iced::Size::ZERO, iced::Size::new(CARD_WIDTH, 800.0)),
        );
        let a11y =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        a11y.root()
            .iter()
            .chain(a11y.children())
            .filter_map(|entry| {
                entry
                    .node()
                    .label()
                    .or_else(|| entry.node().value())
                    .map(str::to_owned)
            })
            .collect()
    }

    #[test]
    fn title_first_header_drops_read_timestamp_and_keeps_icon_only_state() {
        let now_ms = 1_000 + 7 * 60 * 60 * 1_000;
        let card = sample_card();
        let texts = accessible_texts(&card, now_ms);

        // Title leads the card; repo/number and updated sit in the muted metadata.
        let title_pos = texts
            .iter()
            .position(|text| text.contains("list Instagram accounts"))
            .expect("title is rendered");
        let meta_pos = texts
            .iter()
            .position(|text| text.contains("acme/widgets #17539"))
            .expect("metadata line is rendered");
        assert!(title_pos < meta_pos, "title precedes repository metadata");

        // No "read ... ago" timestamp anywhere on the card.
        assert!(
            texts.iter().all(|text| !text.contains("read ")),
            "card must not show a read timestamp: {texts:?}"
        );

        // Bare PR state glyph carries its accessible state without adding a
        // separate visible text state label pill.
        assert!(texts.iter().any(|text| text == "Open pull request"));
        assert!(texts.iter().all(|text| text != "Open"));

        // Compact icon actions remain reachable by accessible name.
        assert!(texts.iter().any(|text| text == "Open pull request"));
        assert!(texts.iter().any(|text| text == "Copy link"));

        // Status rows, author/branches, diff stat with file count, and cagents
        // places all render.
        assert!(texts.iter().any(|text| text == "Checks: 4 passed"));
        assert!(texts.iter().any(|text| text == "Approved"));
        assert!(texts.iter().any(|text| text == "No merge conflicts"));
        assert!(texts.iter().any(|text| text == "+1,133"));
        assert!(texts.iter().any(|text| text == "\u{2212}140"));
        assert!(texts.iter().any(|text| text == "\u{b7} 12 files"));
        assert!(
            texts
                .iter()
                .any(|text| text == "alice \u{b7} feat/b2b-accounts \u{2192} main")
        );
        assert!(texts.iter().any(|text| text == "In cagents"));
        assert!(texts.iter().any(|text| text == "Open the channel B2B sync"));
        assert!(texts.iter().any(|text| text == "Open Claude review"));
    }

    #[test]
    fn a_card_says_whether_the_chat_or_an_agent_of_its_did_the_work() {
        let mut card = sample_card();
        let says = |card: &Card, said: &str| {
            accessible_texts(card, 10_000)
                .iter()
                .any(|text| text == said)
        };
        assert!(says(&card, "This chat pushed to its branch"));
        card.by_agent = true;
        card.relation = Some(Relation::Created);
        assert!(says(&card, "An agent of this chat opened it"));
    }

    #[test]
    fn bare_card_without_title_leads_with_reference_once() {
        let mut card = sample_card();
        card.title = None;
        card.updated_at = None;
        card.author = None;
        card.head = None;
        card.base = None;
        card.status = Status::default();
        card.size = None;
        card.relation = None;
        card.places = Arc::from([]);

        assert_eq!(meta_line(&card, 10_000), None);
        let texts = accessible_texts(&card, 10_000);
        let ref_count = texts
            .iter()
            .filter(|text| *text == "acme/widgets #17539")
            .count();
        assert_eq!(ref_count, 1);

        // Blank/whitespace titles also fall back cleanly to the reference.
        card.title = Some("   ".into());
        assert_eq!(meta_line(&card, 10_000), None);
        let texts = accessible_texts(&card, 10_000);
        let ref_count = texts
            .iter()
            .filter(|text| *text == "acme/widgets #17539")
            .count();
        assert_eq!(ref_count, 1);
    }

    #[test]
    fn issue_states_sharing_a_glyph_are_named_in_metadata_without_a_chip() {
        let mut card = sample_card();
        card.kind = ReferenceKind::Issue;
        card.address = "https://github.com/acme/widgets/issues/17539".into();
        card.state = Some(ReferenceState::Issue(IssueState::NotPlanned));
        assert!(
            meta_line(&card, 1_000 + 60_000)
                .unwrap()
                .contains("Not planned")
        );
        let texts = accessible_texts(&card, 1_000 + 60_000);
        assert!(texts.iter().any(|text| text == "Open on GitHub"));

        card.state = Some(ReferenceState::Issue(IssueState::Duplicate));
        assert!(
            meta_line(&card, 1_000 + 60_000)
                .unwrap()
                .contains("Duplicate")
        );
    }

    #[test]
    fn diff_stat_formats_grouped_counts_and_singular_or_plural_files() {
        assert_eq!(
            diff_stat_parts(Size {
                additions: 1133,
                deletions: 140,
                files: Some(12),
            }),
            (
                "+1,133".to_owned(),
                "\u{2212}140".to_owned(),
                Some("\u{b7} 12 files".to_owned()),
            )
        );
        assert_eq!(
            diff_stat_parts(Size {
                additions: 3,
                deletions: 1,
                files: Some(1),
            }),
            (
                "+3".to_owned(),
                "\u{2212}1".to_owned(),
                Some("\u{b7} 1 file".to_owned()),
            )
        );
        assert_eq!(
            diff_stat_parts(Size {
                additions: 10,
                deletions: 0,
                files: None,
            }),
            ("+10".to_owned(), "\u{2212}0".to_owned(), None)
        );
    }
}
