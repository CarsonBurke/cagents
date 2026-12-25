//! The projects of the person's other computers, listed after this one's.
//!
//! A window that shows several computers lists what each of the others has:
//! its projects, and their channels with what their agents are doing. The
//! rows are kept apart from [`SidebarProject`] and [`SidebarChannel`], so no
//! command that acts on a checkout, a pane or a channel of this window can
//! be offered for one, or be handed one by a mistaken match on a path. A row
//! names the computer it is on, and pressing it goes there.

use std::sync::Arc;

use super::*;
use crate::device::DeviceId;

/// Another computer, as a row goes to it: by name, and only while the name is
/// still that computer's.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ElsewhereComputer {
    /// The name that opens the computer, which can differ from what the list
    /// calls it: this computer is `local`.
    pub target: String,
    /// The ID its daemon reported, or `None` from a daemon too old to have
    /// one.
    pub device_id: Option<DeviceId>,
}

/// A project on another computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElsewhereProject {
    /// The computer, as the list names it.
    pub device: String,
    /// Where a press on the project's channels goes.
    pub computer: ElsewhereComputer,
    /// Where the project is on that computer. The same path on two computers
    /// is two projects.
    pub repository: PathBuf,
    pub name: String,
    pub channels: Vec<ElsewhereChannel>,
    /// Why the computer can't be reached now, in a sentence. Its rows stay,
    /// as it last had them, without what its agents were doing: nobody knows
    /// whether they still are.
    pub away: Option<String>,
}

/// A channel of an [`ElsewhereProject`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElsewhereChannel {
    pub id: ChannelId,
    pub title: String,
    /// Whether anything is open in it.
    pub open: bool,
    pub attention: AttentionSummary,
}

/// Which project a fold is about: the computer, by the name that opens it,
/// and the path on it. It only folds rows here, so the name is enough.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct ElsewhereKey {
    pub target: String,
    pub repository: PathBuf,
}

impl ElsewhereProject {
    pub fn key(&self) -> ElsewhereKey {
        ElsewhereKey {
            target: self.computer.target.clone(),
            repository: self.repository.clone(),
        }
    }

    /// What `channel`'s row shows of its agents: nothing while the computer
    /// can't be asked.
    fn attention(&self, channel: &ElsewhereChannel) -> AttentionSummary {
        if self.away.is_some() {
            AttentionSummary::default()
        } else {
            channel.attention
        }
    }
}

/// Whether the Attention list or the rail draws `channel`, which matches the
/// search. The rail has room only for news. A computer that can't be asked
/// keeps what needed the user when it was last heard, dimmed: it may still.
///
/// While the pointer holds the list, what it showed stays and only a request
/// joins, as this window's own rows do; see [`ListHold`].
fn glanced_at(
    nav: &NavigationListState,
    project: &ElsewhereProject,
    channel: &ElsewhereChannel,
) -> bool {
    let attention = channel.attention;
    let news = attention.needs_attention()
        || (nav.filter == SidebarFilter::All
            && project.away.is_none()
            && (attention.unread != 0 || attention.activity().is_some()));
    match nav.list_hold.get() {
        Some(hold) => hold.elsewhere.contains(&channel.id) || (news && attention.waits_on_user()),
        None => news,
    }
}

/// What the Attention list says when it is empty while a computer can't be
/// asked whether anything there needs the user.
pub(in crate::sidebar) fn unasked(projects: &[Arc<ElsewhereProject>]) -> Option<String> {
    let away: BTreeSet<&str> = projects
        .iter()
        .filter(|project| project.away.is_some())
        .map(|project| project.device.as_str())
        .collect();
    let who = match away.len() {
        0 => return None,
        1 => (*away.first()?).to_owned(),
        count => format!("{count} computers"),
    };
    Some(format!(
        "Nothing here needs your attention, but {who} can’t be asked"
    ))
}

/// The channels [`listed`] keeps, folded or not.
pub(in crate::sidebar) fn listed_channels<'a>(
    projects: &'a [Arc<ElsewhereProject>],
    nav: &NavigationListState,
    compact: bool,
) -> impl Iterator<Item = ChannelId> + 'a {
    listed(projects, nav, compact)
        .into_iter()
        .flat_map(|row| row.channels)
        .map(|channel| channel.id)
}

/// A project as the list draws it now: the channels that match.
pub(in crate::sidebar) struct Listed<'a> {
    project: &'a ElsewhereProject,
    /// How many of its channels match, which the rail doesn't all draw.
    matching: usize,
    channels: Vec<&'a ElsewhereChannel>,
    folded: bool,
}

/// The projects the search and the filter leave, in their own order. A
/// project whose name or computer matches keeps all its channels.
pub(in crate::sidebar) fn listed<'a>(
    projects: &'a [Arc<ElsewhereProject>],
    nav: &NavigationListState,
    compact: bool,
) -> Vec<Listed<'a>> {
    let query = project_filter_query(nav, compact);
    let matches = |text: &str| search_score(&fold(text), &query).is_some();
    projects
        .iter()
        .filter_map(|project| {
            let whole = query.is_empty()
                || matches(&project.name)
                || matches(&project.device)
                || matches(&project.repository.to_string_lossy());
            let attention = nav.filter == SidebarFilter::Attention;
            let mut channels: Vec<_> = project
                .channels
                .iter()
                .filter(|channel| whole || matches(&channel.title))
                .filter(|channel| !attention || glanced_at(nav, project, channel))
                .collect();
            let matching = channels.len();
            if compact && !attention && query.is_empty() {
                channels.retain(|channel| glanced_at(nav, project, channel));
            }
            let listed = !channels.is_empty() || (whole && !attention);
            listed.then(|| Listed {
                project,
                matching,
                folded: query.is_empty() && nav.folded_elsewhere.contains(&project.key()),
                channels,
            })
        })
        .collect()
}

/// The first channel on another computer that a search finds, which Enter
/// opens when nothing on this one matches.
pub fn first_elsewhere_result(
    model: &SidebarModel,
    state: &SidebarState,
    compact: bool,
) -> Option<(ElsewhereComputer, ChannelId)> {
    if project_filter_query(&state.nav, compact).is_empty() {
        return None;
    }
    listed(&model.elsewhere, &state.nav, compact)
        .into_iter()
        .find_map(|row| Some((row.project.computer.clone(), row.channels.first()?.id)))
}

/// The row of `channel` on the computer `target` opens.
pub fn elsewhere_channel_focus_id(target: &str, channel: ChannelId) -> Id {
    stable_id(format!("elsewhere.{target}.{channel}"))
}

/// The rows of every listed project, one group each.
pub(in crate::sidebar) fn section(
    rows: &[Listed<'_>],
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let groups = rows.iter().map(|row| group(row, nav, compact, modal_open));
    widget::column::with_children(groups.collect::<Vec<_>>())
        .spacing(if compact { space::XS } else { space::S })
        .width(Length::Fill)
        .into()
}

fn group(
    row: &Listed<'_>,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let mut rows = vec![header(row, nav, compact, modal_open)];
    if !row.folded {
        rows.extend(
            row.channels
                .iter()
                .map(|channel| channel_row(row.project, channel, nav, compact, modal_open)),
        );
    }
    widget::column::with_children(rows)
        .width(Length::Fill)
        .into()
}

fn header(
    row: &Listed<'_>,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let project = row.project;
    let grid = RowGrid::project(compact);
    let away = project.away.is_some();
    // An unfolded project's channels show their own state.
    let attention = if row.folded {
        row.channels
            .iter()
            .fold(AttentionSummary::default(), |mut all, channel| {
                all.add(project.attention(channel));
                all
            })
    } else {
        AttentionSummary::default()
    };
    let content = if compact {
        let (initials, color) = project_identity(&project.name);
        grid.rail(
            rail::project_chip(None, initials, color, away),
            rail::Badges::attention(attention),
        )
    } else {
        let status = attention
            .folded_header_state()
            .map(|state| status_of(attention, state, StatusTooltip::Row, FailureWord::Shown));
        let ink = if away { RowInk::Muted } else { RowInk::Full };
        let label = widget::row::with_children(vec![
            // The name keeps the width it needs and the computer gives way
            // first, as a pane's place does.
            search_text(
                &project.name,
                &nav.query,
                design::TEXT_HEADING,
                ink.text_class(),
                TitleWeight::Heading,
            )
            .into(),
            crate::ui_controls::fade_text(format!(" · {}", project.device))
                .size(CHILD_ROW_TEXT_SIZE)
                .class(theme::Text::Custom(design::secondary_text))
                .width(Length::Fill)
                .into(),
        ])
        .align_y(Alignment::Center)
        .width(Length::Fill);
        grid.content(
            crate::ui_controls::project_icon(None, ROW_ICON_SIZE),
            Some(label.into()),
            None,
        )
        .push_maybe(status.map(|status| status.element))
        .push(crate::ui_controls::passive_icon(
            if row.folded {
                Icon::ChevronRight
            } else {
                Icon::ChevronDown
            }
            .handle(),
            CHILD_ROW_ICON_SIZE,
        ))
    };
    let contents = folded_contents(row.matching, 0, "");
    let mut name = format!(
        "{} project {} on {}, {contents}",
        if row.folded { "Expand" } else { "Collapse" },
        project.name,
        project.device
    );
    let mut tip = format!(
        "{} on {}\n{}\n{contents}",
        project.name,
        project.device,
        project.repository.display()
    );
    let news = attention.description();
    if !news.is_empty() {
        name.push_str(&format!(", {news}"));
        tip.push_str(&format!("\n{news}"));
    }
    if let Some(reason) = &project.away {
        name.push_str(&format!(". {reason}"));
        tip.push_str(&format!("\n{reason}"));
    }
    let control = grid
        .control(content, false)
        .id(stable_id(format!(
            "elsewhere.{}.{}",
            project.computer.target,
            project.repository.display()
        )))
        .name(name)
        .on_press_maybe(gated(
            SidebarAction::ToggleElsewhere(project.key()),
            modal_open,
        ));
    grid.mount(crate::interaction::tooltip(control, tip))
}

fn channel_row(
    project: &ElsewhereProject,
    channel: &ElsewhereChannel,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let attention = project.attention(channel);
    let unread = attention.unread != 0;
    let ink = if project.away.is_some() {
        RowInk::Muted
    } else {
        RowInk::of(channel.open, unread)
    };
    let glyph = row_glyph(
        WorkspaceGlyph::Channel,
        ink,
        if compact {
            rail::CHILD_GLYPH
        } else {
            CHILD_ROW_ICON_SIZE
        },
    );
    let content = if compact {
        grid.rail(glyph, rail::Badges::attention(attention))
    } else {
        let label = search_text(
            &channel.title,
            &nav.query,
            CHILD_ROW_TEXT_SIZE,
            ink.text_class(),
            TitleWeight::news(unread),
        )
        .width(Length::Fill)
        .into();
        let (status, _) = RowStatus::split(attention_status(
            attention,
            StatusTooltip::Row,
            FailureWord::Shown,
        ));
        grid.content(glyph, Some(label), status)
    };
    let mut name = format!("Channel {} on {}", channel.title, project.device);
    let mut tip = format!("{}\nOpens on {}", channel.title, project.device);
    let news = attention.description();
    if !news.is_empty() {
        name.push_str(&format!(", {news}"));
        tip.push_str(&format!("\n{news}"));
    }
    if let Some(reason) = &project.away {
        name.push_str(&format!(". {reason}"));
        tip.push_str(&format!("\n{reason}"));
    }
    let control = grid
        .control(content, false)
        .id(elsewhere_channel_focus_id(
            &project.computer.target,
            channel.id,
        ))
        .name(name)
        .on_press_maybe(gated(
            SidebarAction::OpenElsewhere {
                computer: project.computer.clone(),
                channel: channel.id,
            },
            modal_open,
        ));
    grid.mount(crate::interaction::tooltip(control, tip))
}

#[cfg(test)]
mod tests;
