//! The projects of the person's other computers, listed after this one's.
//!
//! A window that shows several computers lists what each of the others has:
//! its projects, and their channels with what their agents are doing. The
//! rows are kept apart from [`SidebarProject`] and [`SidebarChannel`], so no
//! command that acts on a checkout, a pane or a channel of this window can
//! be offered for one, or be handed one by a mistaken match on a path. A row
//! names the computer it is on, and pressing it goes there.
//!
//! A project the person linked with one here, or that is a clone of the same
//! repository, is listed with it: its channels follow this window's own, under
//! one header, each with its computer beside it. It stays a project of its own
//! type, so the header's commands still reach only this window's copy.

use std::{rc::Rc, sync::Arc};

use super::*;
use crate::{device::DeviceId, project_catalog::Location};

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
    /// The computer's ID as a link between projects records it, which this
    /// computer has too, unlike [`ElsewhereComputer::device_id`]. `None`
    /// while the project can't be linked: until its daemon and this window's
    /// have each said theirs.
    pub link: Option<DeviceId>,
    /// What the project is listed with, if it was linked or matched with
    /// another: only itself while none of the others is listed.
    pub joined: Option<ElsewhereJoin>,
}

/// What a linked or matched [`ElsewhereProject`] is listed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElsewhereJoin {
    /// This window's copy of the project, if it has one. Its header and
    /// rows lead while the window lists it.
    pub here: Option<PathBuf>,
    /// The first of the other computers' copies, which leads otherwise. It
    /// may be the project itself.
    pub first: ElsewhereKey,
    /// Whether two or more of the other computers' copies are listed.
    pub shared: bool,
}

/// A row of another computer that has the keyboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElsewhereFocus {
    /// The computer, as the list names it.
    pub device: String,
    /// Whether it is a channel's row rather than a project's header.
    pub channel: bool,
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

    /// What its agents do, as a folded header sums it up.
    fn news(&self) -> AttentionSummary {
        self.channels
            .iter()
            .fold(AttentionSummary::default(), |mut all, channel| {
                all.add(self.attention(channel));
                all
            })
    }

    fn location(&self) -> Option<Location> {
        Some(Location {
            device: self.link?,
            path: self.repository.clone(),
        })
    }

    /// The menu line that takes the project out of its group. It gives a copy
    /// `shown` with another a row of its own again; one listed alone has that.
    pub(in crate::sidebar) fn separation(&self, shown: bool) -> Option<(String, SidebarAction)> {
        let label = if shown {
            format!("List {}’s copy separately", self.owner())
        } else {
            "Separate from projects not listed now".into()
        };
        Some((label, SidebarAction::SeparateElsewhere(self.location()?)))
    }

    /// The computer's name inside a sentence.
    fn owner(&self) -> &str {
        if self.computer.target == "local" {
            "this computer"
        } else {
            &self.device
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
        Some(hold) => {
            holds(hold, &project.computer.target, channel.id) || (news && attention.waits_on_user())
        }
        None => news,
    }
}

/// Whether the pointer holds the row of `channel` on the computer `target`
/// opens. Two computers can have a channel of one ID.
fn holds(hold: &ListHold, target: &str, channel: ChannelId) -> bool {
    held_place(hold, target, channel).is_some()
}

/// Where among the held rows of that computer the row is.
fn held_place(hold: &ListHold, target: &str, channel: ChannelId) -> Option<usize> {
    hold.elsewhere
        .get(target)?
        .iter()
        .position(|held| *held == channel)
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

/// The channels [`listed`] keeps, folded or not, by the name that opens
/// their computer.
pub(in crate::sidebar) fn listed_channels(
    projects: &[Arc<ElsewhereProject>],
    here: &[SidebarProject],
    nav: &NavigationListState,
    compact: bool,
) -> HeldChannels {
    let mut channels = HeldChannels::new();
    for row in listed(projects, here, nav, compact) {
        if !row.channels.is_empty() {
            channels
                .entry(row.project.computer.target.clone())
                .or_default()
                .extend(row.channels.iter().map(|channel| channel.id));
        }
    }
    channels
}

/// Other computers' channels, by the name that opens each computer, in the
/// order they came to be listed.
pub(in crate::sidebar) type HeldChannels = BTreeMap<String, Vec<ChannelId>>;

/// A project as the list draws it now: the channels that match.
pub(in crate::sidebar) struct Listed<'a> {
    project: &'a ElsewhereProject,
    /// How many of its channels match, which the rail doesn't all draw.
    matching: usize,
    channels: Vec<&'a ElsewhereChannel>,
}

/// This window's copy of `project`, if they are linked and the window lists
/// it.
fn beside<'a>(
    project: &ElsewhereProject,
    here: &'a [SidebarProject],
) -> Option<&'a SidebarProject> {
    let path = project.joined.as_ref()?.here.as_ref()?;
    here.iter().find(|own| own.repository == *path)
}

/// The projects the search and the filter leave, in their own order. A
/// project keeps all its channels when its name or computer matches, or the
/// name of this window's copy, whose header it is under.
///
/// Under the pointer, a channel that joins follows those of its project the
/// list already shows.
pub(in crate::sidebar) fn listed<'a>(
    projects: &'a [Arc<ElsewhereProject>],
    here: &[SidebarProject],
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
                || matches(&project.repository.to_string_lossy())
                || beside(project, here).is_some_and(|own| own.matches(&query));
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
            if let Some(hold) = nav.list_hold.get() {
                channels.sort_by_cached_key(|channel| {
                    held_place(hold, &project.computer.target, channel.id).unwrap_or(usize::MAX)
                });
            }
            let listed = !channels.is_empty() || (whole && !attention);
            listed.then(|| Listed {
                project,
                matching,
                channels,
            })
        })
        .collect()
}

/// Another computer's copy of a project, as one header lists it.
#[derive(Debug, Clone)]
pub(in crate::sidebar) struct ListedCopy<'a> {
    project: &'a ElsewhereProject,
    /// Its channels the list draws, or `None` where the search or the filter
    /// leaves it out. Its header still speaks for it.
    channels: Option<Vec<&'a ElsewhereChannel>>,
}

/// Copies under one header that is not this window's.
pub(in crate::sidebar) struct Block<'a> {
    /// The copy that names the header, folds it and is first in it.
    lead: &'a ElsewhereProject,
    rows: Vec<Listed<'a>>,
    folded: bool,
}

/// The other computers' projects, by the header each is under.
#[derive(Default)]
pub(in crate::sidebar) struct Blocks<'a> {
    beside: BTreeMap<ProjectId, Vec<ListedCopy<'a>>>,
    rest: Vec<Block<'a>>,
}

impl<'a> Blocks<'a> {
    /// Where the list draws each project now. One linked with a project the
    /// window doesn't list, as while that is closed, is under another
    /// computer's header, or its own.
    pub(in crate::sidebar) fn of(
        projects: &'a [Arc<ElsewhereProject>],
        here: &[SidebarProject],
        nav: &NavigationListState,
        compact: bool,
    ) -> Self {
        let mut blocks = Self::default();
        if projects.is_empty() {
            return blocks;
        }
        let searching = !project_filter_query(nav, compact).is_empty();
        let mut rows = listed(projects, here, nav, compact).into_iter().peekable();
        for project in projects {
            let project: &ElsewhereProject = project;
            let row = rows.next_if(|row| std::ptr::eq(row.project, project));
            if let Some(own) = beside(project, here) {
                blocks.beside.entry(own.id).or_default().push(ListedCopy {
                    project,
                    channels: row.map(|row| row.channels),
                });
                continue;
            }
            let Some(row) = row else { continue };
            let lead = project
                .joined
                .as_ref()
                .and_then(|join| projects.iter().find(|other| other.key() == join.first))
                .map_or(project, |lead| &**lead);
            match blocks
                .rest
                .iter_mut()
                .find(|block| std::ptr::eq(block.lead, lead))
            {
                Some(block) => block.rows.push(row),
                None => blocks.rest.push(Block {
                    lead,
                    folded: !searching && nav.folded_elsewhere.contains(&lead.key()),
                    rows: vec![row],
                }),
            }
        }
        blocks
    }

    /// This window's projects that a copy keeps in the list, whatever of
    /// their own the search or the filter leaves.
    pub(in crate::sidebar) fn kept(&self) -> BTreeSet<ProjectId> {
        self.beside
            .iter()
            .filter(|(_, copies)| copies.iter().any(|copy| copy.channels.is_some()))
            .map(|(id, _)| *id)
            .collect()
    }

    /// The copies listed under this window's `project`.
    pub(in crate::sidebar) fn take(&mut self, project: ProjectId) -> Vec<ListedCopy<'a>> {
        self.beside.remove(&project).unwrap_or_default()
    }

    /// Those under a header that isn't this window's.
    pub(in crate::sidebar) fn rest(&self) -> &[Block<'a>] {
        &self.rest
    }
}

/// What `copies` add to the folded header above them.
pub(in crate::sidebar) fn news(copies: &[ListedCopy<'_>]) -> AttentionSummary {
    copies
        .iter()
        .fold(AttentionSummary::default(), |mut all, copy| {
            all.add(copy.project.news());
            all
        })
}

/// What a header says of each of `copies`: its computer, and while `folded`
/// what is in it and what its agents do.
pub(in crate::sidebar) fn described(copies: &[ListedCopy<'_>], folded: bool) -> Vec<String> {
    copies
        .iter()
        .map(|copy| {
            let project = copy.project;
            let mut line = format!("Also on {}", project.owner());
            if folded {
                line.push_str(": ");
                line.push_str(&folded_contents(project.channels.len(), 0, ""));
                let news = project.news().description();
                if !news.is_empty() {
                    line.push_str(", ");
                    line.push_str(&news);
                }
            }
            if let Some(reason) = &project.away {
                line.push_str(". ");
                line.push_str(reason);
            }
            line
        })
        .collect()
}

/// The rows of `copies` under the header they share.
pub(in crate::sidebar) fn rows_beside(
    copies: &[ListedCopy<'_>],
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Vec<Element<'static, SidebarAction>> {
    copies
        .iter()
        .flat_map(|copy| {
            copy.channels.iter().flatten().map(move |channel| {
                channel_row(
                    copy.project,
                    channel,
                    nav,
                    compact,
                    modal_open,
                    Place::Shown,
                )
            })
        })
        .collect()
}

/// The menu lines a header has for the copies under it.
pub(in crate::sidebar) fn separations(copies: &[ListedCopy<'_>]) -> Vec<(String, SidebarAction)> {
    copies
        .iter()
        .filter_map(|copy| copy.project.separation(true))
        .collect()
}

/// This window's projects a project of another computer can be shown with.
struct Offer {
    name: String,
    repository: PathBuf,
    /// The computers whose copy it already shows.
    taken: Vec<DeviceId>,
}

/// The projects of `offers` that `location`, a project called `name`, can go
/// with, and what choosing each does. Those called the same come first, and
/// names that repeat say where each is.
fn choices(offers: &[Offer], name: &str, location: &Location) -> Vec<(String, SidebarAction)> {
    let mut open: Vec<_> = offers
        .iter()
        .filter(|offer| !offer.taken.contains(&location.device))
        .collect();
    open.sort_by_key(|offer| offer.name != name);
    open.iter()
        .map(|offer| {
            let repeats = open.iter().filter(|other| other.name == offer.name).count() > 1;
            let label = if repeats {
                format!("{} ({})", offer.name, offer.repository.display())
            } else {
                offer.name.clone()
            };
            let link = SidebarAction::LinkElsewhere {
                location: location.clone(),
                project: offer.repository.clone(),
            };
            (label, link)
        })
        .collect()
}

/// What the menu of a header that isn't this window's offers.
enum HeaderMenu {
    /// To end the link of each copy under the header.
    Separate(Vec<(String, SidebarAction)>),
    /// To list the project, by its name and place, with one here.
    Link(String, Location, Rc<[Offer]>),
}

impl HeaderMenu {
    fn is_empty(&self) -> bool {
        match self {
            Self::Separate(copies) => copies.is_empty(),
            Self::Link(_, location, offers) => offers
                .iter()
                .all(|offer| offer.taken.contains(&location.device)),
        }
    }

    fn on(self, header: Element<'static, SidebarAction>) -> Element<'static, SidebarAction> {
        use widget::menu::{Item, items};
        fn buttons(lines: &[(String, SidebarAction)]) -> Vec<Item<RunAction<'_>, String>> {
            lines
                .iter()
                .map(|(label, action)| Item::Button(label.clone(), None, RunAction(action)))
                .collect()
        }
        if self.is_empty() {
            return header;
        }
        crate::interaction::context_menu_lazy(header, move || match &self {
            Self::Separate(copies) => items(&HashMap::new(), buttons(copies)),
            Self::Link(name, location, offers) => {
                let choices = choices(offers, name, location);
                items(
                    &HashMap::new(),
                    vec![Item::Folder(
                        "Show with a project here".into(),
                        buttons(&choices),
                    )],
                )
            }
        })
    }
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
    let blocks = Blocks::of(&model.elsewhere, &model.projects, &state.nav, compact);
    // In the order the list draws them: those under this window's projects,
    // then the rest.
    let own = filtered_projects(
        &model.projects,
        model.project_menus(),
        &state.nav,
        state.drawn_followed_card(),
        compact,
        &blocks.kept(),
    );
    let beside = own
        .iter()
        .filter_map(|own| blocks.beside.get(&own.project.id))
        .flatten()
        .filter_map(|copy| Some((copy.project, copy.channels.as_ref()?)));
    let rest = blocks
        .rest
        .iter()
        .flat_map(|block| &block.rows)
        .map(|row| (row.project, &row.channels));
    beside
        .chain(rest)
        .find_map(|(project, channels)| Some((project.computer.clone(), channels.first()?.id)))
}

/// Whether `project`, one of this window's, is in the list only for another
/// computer's copy of it, which matches where nothing of its own does.
pub fn listed_for_elsewhere(
    model: &SidebarModel,
    state: &SidebarState,
    compact: bool,
    project: ProjectId,
) -> bool {
    let kept = Blocks::of(&model.elsewhere, &model.projects, &state.nav, compact).kept();
    kept.contains(&project)
        && !filtered_projects(
            &model.projects,
            model.project_menus(),
            &state.nav,
            state.drawn_followed_card(),
            compact,
            &BTreeSet::new(),
        )
        .iter()
        .any(|own| own.project.id == project)
}

/// What the ids of other computers' rows, and of no others, begin with.
const ROW: &str = "elsewhere.";

/// Whether `id` is of a row of another computer.
pub fn is_elsewhere_row(id: &Id) -> bool {
    use cosmic::iced::core::id::Internal;
    matches!(&id.0, Internal::Custom(_, name)
        if name.strip_prefix(ID_PREFIX).is_some_and(|name| name.starts_with(ROW)))
}

/// The row of `channel` on the computer `target` opens.
pub fn elsewhere_channel_focus_id(target: &str, channel: ChannelId) -> Id {
    stable_id(format!("{ROW}{target}.{channel}"))
}

/// The header of a project on the computer `target` opens.
fn header_focus_id(target: &str, repository: &Path) -> Id {
    stable_id(format!("{ROW}{target}.{}", repository.display()))
}

/// Which row of another computer has the keyboard, if one does.
pub fn focused_elsewhere(model: &SidebarModel) -> cosmic::iced::Task<Option<ElsewhereFocus>> {
    cosmic::iced::advanced::widget::operate(focused_elsewhere_probe(model))
}

/// The operation behind [`focused_elsewhere`].
pub(in crate::sidebar) fn focused_elsewhere_probe(
    model: &SidebarModel,
) -> impl cosmic::iced::advanced::widget::Operation<Option<ElsewhereFocus>> + use<> {
    use cosmic::iced::advanced::widget::{Operation, operation};
    struct Probe {
        rows: HashMap<Id, ElsewhereFocus>,
        focused: Option<ElsewhereFocus>,
    }
    impl Operation<Option<ElsewhereFocus>> for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Option<ElsewhereFocus>>)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: cosmic::iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused()
                && let Some(row) = id.and_then(|id| self.rows.get(id))
            {
                self.focused = Some(row.clone());
            }
        }
        // Always answers, so the caller hears that none has it too.
        fn finish(&self) -> operation::Outcome<Option<ElsewhereFocus>> {
            operation::Outcome::Some(self.focused.clone())
        }
    }
    let rows = model.elsewhere.iter().flat_map(|project| {
        let project: &ElsewhereProject = project;
        let target = &project.computer.target;
        let row = move |channel| ElsewhereFocus {
            device: project.owner().to_owned(),
            channel,
        };
        std::iter::once((header_focus_id(target, &project.repository), row(false))).chain(
            project
                .channels
                .iter()
                .map(move |channel| (elsewhere_channel_focus_id(target, channel.id), row(true))),
        )
    });
    Probe {
        rows: rows.collect(),
        focused: None,
    }
}

/// `row`, answering the keys that delete a row of this window's: nothing on
/// another computer is changed from here, and a key that did nothing at all
/// would leave the person guessing.
fn refusing_deletion(
    row: Element<'static, SidebarAction>,
    project: &ElsewhereProject,
    channel: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    if modal_open {
        return row;
    }
    let focus = ElsewhereFocus {
        device: project.owner().to_owned(),
        channel,
    };
    crate::interaction::focused_key(row, move |event| {
        use cosmic::iced::keyboard::{Event, Key, key::Named};
        matches!(
            event,
            Event::KeyPressed {
                key: Key::Named(Named::Delete | Named::Backspace),
                repeat: false,
                ..
            }
        )
        .then(|| SidebarAction::RefuseElsewhere(focus.clone()))
    })
}

/// The rows of every project under no header of this window's, one group per
/// header.
pub(in crate::sidebar) fn section(
    blocks: &Blocks<'_>,
    here: &[SidebarProject],
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let offers: Rc<[Offer]> = here
        .iter()
        .map(|own| Offer {
            name: own.name.clone(),
            repository: own.repository.clone(),
            taken: blocks
                .beside
                .get(&own.id)
                .into_iter()
                .flatten()
                .filter_map(|copy| copy.project.link)
                .collect(),
        })
        .collect();
    let groups = blocks
        .rest
        .iter()
        .map(|block| group(block, &offers, nav, compact, modal_open));
    widget::column::with_children(groups.collect::<Vec<_>>())
        .spacing(if compact { space::XS } else { space::S })
        .width(Length::Fill)
        .into()
}

fn group(
    block: &Block<'_>,
    offers: &Rc<[Offer]>,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let mut rows = vec![header(block, offers, nav, compact, modal_open)];
    if !block.folded {
        let place = if block.is_shared() {
            Place::Shown
        } else {
            // The header above it says where it is.
            Place::Implied
        };
        rows.extend(block.rows.iter().flat_map(|row| {
            row.channels.iter().map(move |channel| {
                channel_row(row.project, channel, nav, compact, modal_open, place)
            })
        }));
    }
    widget::column::with_children(rows)
        .width(Length::Fill)
        .into()
}

impl Block<'_> {
    /// Whether the header is over more than one computer's copy.
    fn is_shared(&self) -> bool {
        self.rows
            .iter()
            .any(|row| !std::ptr::eq(row.project, self.lead))
    }

    /// Its computers, the one the header is named after first.
    fn computers(&self) -> String {
        std::iter::once(self.lead)
            .chain(
                self.rows
                    .iter()
                    .map(|row| row.project)
                    .filter(|project| !std::ptr::eq(*project, self.lead)),
            )
            .map(|project| project.device.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn header(
    block: &Block<'_>,
    offers: &Rc<[Offer]>,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let project = block.lead;
    let grid = RowGrid::project(compact);
    // One that answers keeps the header of several at full strength.
    let away = block.rows.iter().all(|row| row.project.away.is_some());
    // An unfolded project's channels show their own state.
    let attention = if block.folded {
        block
            .rows
            .iter()
            .flat_map(|row| {
                let project = row.project;
                row.channels
                    .iter()
                    .map(move |channel| project.attention(channel))
            })
            .fold(AttentionSummary::default(), |mut all, attention| {
                all.add(attention);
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
            crate::ui_controls::fade_text(format!(" · {}", block.computers()))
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
            if block.folded {
                Icon::ChevronRight
            } else {
                Icon::ChevronDown
            }
            .handle(),
            CHILD_ROW_ICON_SIZE,
        ))
    };
    let matching = block.rows.iter().map(|row| row.matching).sum();
    let contents = folded_contents(matching, 0, "");
    let mut name = format!(
        "{} project {} on {}, {contents}",
        if block.folded { "Expand" } else { "Collapse" },
        project.name,
        block.computers()
    );
    let mut tip = format!(
        "{} on {}\n{}\n{contents}",
        project.name,
        block.computers(),
        project.repository.display()
    );
    let news = attention.description();
    if !news.is_empty() {
        name.push_str(&format!(", {news}"));
        tip.push_str(&format!("\n{news}"));
    }
    for reason in block
        .rows
        .iter()
        .filter_map(|row| row.project.away.as_ref())
    {
        name.push_str(&format!(". {reason}"));
        tip.push_str(&format!("\n{reason}"));
    }
    let control = grid
        .control(content, false)
        .id(header_focus_id(
            &project.computer.target,
            &project.repository,
        ))
        .name(name)
        .on_press_maybe(gated(
            SidebarAction::ToggleElsewhere(project.key()),
            modal_open,
        ));
    let header = refusing_deletion(
        grid.mount(crate::interaction::tooltip(control, tip)),
        project,
        false,
        modal_open,
    );
    if modal_open {
        return header;
    }
    // One whose partners the window doesn't list now is linked all the same,
    // and goes with no other project until the person ends that.
    let menu = if let Some(join) = &project.joined {
        HeaderMenu::Separate(
            block
                .rows
                .iter()
                .filter_map(|row| row.project.separation(join.shared))
                .collect(),
        )
    } else if let Some(location) = project.location() {
        HeaderMenu::Link(project.name.clone(), location, offers.clone())
    } else {
        // Its computer never said which it is.
        return header;
    };
    menu.on(header)
}

/// Whether a channel's row says which computer it is on, beyond its tooltip
/// and its name to a screen reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Shown,
    Implied,
}

/// The widest a computer's name gets beside a channel's title, which matters
/// more and gives way only to this.
const PLACE_WIDTH: f32 = 96.0;

fn channel_row(
    project: &ElsewhereProject,
    channel: &ElsewhereChannel,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
    place: Place,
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
        let label: Element<'static, SidebarAction> = search_text(
            &channel.title,
            &nav.query,
            CHILD_ROW_TEXT_SIZE,
            ink.text_class(),
            TitleWeight::news(unread),
        )
        .width(Length::Fill)
        .into();
        let label = match place {
            Place::Implied => label,
            Place::Shown => widget::row::with_children(vec![
                label,
                widget::container(
                    crate::ui_controls::fade_text(project.device.clone())
                        .size(CHILD_ROW_TEXT_SIZE)
                        .class(theme::Text::Custom(design::secondary_text)),
                )
                .max_width(PLACE_WIDTH)
                .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into(),
        };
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
    refusing_deletion(
        grid.mount(crate::interaction::tooltip(control, tip)),
        project,
        true,
        modal_open,
    )
}

#[cfg(test)]
mod tests;
