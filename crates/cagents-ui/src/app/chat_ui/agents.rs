//! A conversation's subagents, as its inspector's Agents section lists
//! them, and the bar over the composer while a subagent's transcript is
//! shown, which says whose it is, how it stands, and leads back to the
//! conversation.
//!
//! The section groups what asks something of the reader first, then what is
//! still at work, then what finished, each newest first. Every row is one
//! line on the inspector's list grid: the subagent's name, its model in faint
//! text where it is not the conversation's own, and at the end its state's
//! glyph, unless it finished well. Beside agents started through cagents,
//! which can be any provider's, each name follows its provider's mark. Its
//! tooltip says the rest. Finished subagents fold behind one "N finished" row
//! once there are more than a few, so live work stays on top.
use super::*;
use crate::agent_execution::children::Child;
use view::CHILD_LABEL_CHARS;

/// Where a child is listed: what asks something of the reader first, then
/// what is still going, what finished, and what is known only from an
/// earlier session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Section {
    Attention,
    Working,
    Finished,
    Earlier,
}

impl Section {
    pub(super) fn of(child: &chat::Subagent) -> Self {
        match rank(child) {
            0 => Self::Working,
            FINISHED => Self::Finished,
            EARLIER => Self::Earlier,
            _ => Self::Attention,
        }
    }

    /// Where an agent the conversation started is listed: a closed one
    /// with work that is over, whatever its last run did, since it never
    /// runs again; a failed or interrupted one, or one waiting for an
    /// answer, with what asks something of the reader.
    pub(super) fn of_agent(child: &Child) -> Self {
        use crate::agent_execution::State;
        if child.closed {
            return Self::Finished;
        }
        match child.run.state {
            State::Accepted | State::Running => Self::Working,
            State::Waiting | State::Failed | State::Interrupted => Self::Attention,
            State::Succeeded | State::Cancelled => Self::Finished,
        }
    }

    /// Whether the section is work that is over, which folds once there is
    /// more of it than [`FOLD_AFTER`].
    fn folds(self) -> bool {
        matches!(self, Self::Finished | Self::Earlier)
    }
}

/// The rank follows the child's [`chat::SubagentPhase`], which the status
/// line counts by too, so the list and the status line never disagree.
fn rank(child: &chat::Subagent) -> u8 {
    match child.phase() {
        // A child waiting on its own background work is alive and asks nothing
        // of anyone, so it stays with the working ones rather than in attention.
        chat::SubagentPhase::Working | chat::SubagentPhase::OnBackgroundWork => 0,
        chat::SubagentPhase::Asking => 1,
        chat::SubagentPhase::Failed => 2,
        // A denied child is the reader's own settled answer, not something
        // still asked of them, so it goes with the rest of the work that is over.
        chat::SubagentPhase::Finished => FINISHED,
        chat::SubagentPhase::Earlier => EARLIER,
    }
}

/// The rank of a child that finished, stopped, ended or was denied.
const FINISHED: u8 = 3;
const EARLIER: u8 = 4;

fn child_usage_limit(child: &chat::Subagent, provider: Provider) -> bool {
    matches!(
        child.status,
        chat::ToolStatus::Failed | chat::ToolStatus::Running
    ) && chat::failure::Failure::parse(provider, &child.detail)
        .is_some_and(|failure| failure.kind == chat::failure::FailureKind::AccountLimit)
}

fn child_icon(child: &chat::Subagent, provider: Provider) -> Icon {
    if child.unloaded().is_some() {
        return Icon::History;
    }
    // Stopped by a usage limit, whether it failed on it or waits it out: the
    // limit's own mark, as its conversation's tab and its transcript say.
    if child_usage_limit(child, provider) {
        return Icon::UsageLimit;
    }
    match child.status {
        chat::ToolStatus::Waiting => Icon::AgentBackground,
        chat::ToolStatus::Running if child.waiting => Icon::AgentWaiting,
        chat::ToolStatus::Running => Icon::AgentWorking,
        // As its row and report mark it.
        chat::ToolStatus::Failed => Icon::Error,
        chat::ToolStatus::Denied => Icon::Unavailable,
        chat::ToolStatus::Succeeded => Icon::Check,
        // Stopped, or done without a word on how it went: neither a success
        // nor a failure, and not the Stop control.
        chat::ToolStatus::Stopped | chat::ToolStatus::Ended => Icon::Ended,
    }
}

/// The glyph of an agent the conversation started, for how its run stands.
fn started_agent_icon(child: &Child) -> Icon {
    use crate::agent_execution::State;
    match child.run.state {
        State::Accepted => Icon::AgentBackground,
        State::Running => Icon::AgentWorking,
        State::Waiting => Icon::AgentWaiting,
        State::Succeeded => Icon::Check,
        State::Failed => Icon::Error,
        State::Cancelled => Icon::Ended,
        // Its work may have finished, partly or not at all.
        State::Interrupted => Icon::Warning,
    }
}

/// How an agent stands, at the end of its row, as a sidebar row ends. One
/// that finished well asks nothing and has no mark, as a chat at rest.
fn state_mark<'a>(state: Icon) -> Option<Element<'a, Message>> {
    (state != Icon::Check).then(|| {
        widget::container(crate::sidebar::status_glyph(state, design::ROW_ICON_SIZE))
            .center_x(Length::Fixed(design::list::ICON))
            .into()
    })
}

/// The chevron of a row that shows or hides others, under the states that
/// end theirs.
fn end_chevron<'a>(icon: Icon) -> Element<'a, Message> {
    widget::container(crate::ui_controls::passive_icon(
        icon,
        design::COMPACT_ICON_SIZE,
    ))
    .center_x(Length::Fixed(design::list::ICON))
    .center_y(Length::Fill)
    .into()
}

/// An agent's `name` in its row, followed by the `model` to tell, if any.
/// A long model ID gives way before the name does.
fn with_model<'a>(name: Element<'a, Message>, model: Option<&str>) -> Element<'a, Message> {
    match model {
        Some(model) => crate::ui_controls::trailing_keeping(
            name,
            crate::ui_controls::FadeText::caption(model.to_owned()),
            space::S,
            NAME_KEEPS,
        ),
        None => name,
    }
}

/// The control ID of the row of an agent the conversation started.
pub(super) fn started_control(child: &Child) -> String {
    format!("chat-started-agent-{}", child.agent)
}

/// Whether `child` may have ended before anything of it was sent, as one does
/// whose account or channel is gone once its turn comes. The daemon knows.
pub(super) fn may_never_have_run(child: &Child) -> bool {
    use crate::agent_execution::State;
    child.session.is_none() && matches!(child.run.state, State::Failed | State::Cancelled)
}

/// `row`, which opens what it names somewhere else than where it is listed,
/// marked so by an Open arrow at its trailing edge while the pointer is
/// over it or keyboard focus is on it. The row stays the one control: a
/// click on the arrow is a click on the row, and the keyboard and screen
/// readers meet it once. Rows that leave their pane, in the transcript and in
/// the inspector, are drawn through this, but for those whose end already
/// holds their state.
pub(super) fn opens_elsewhere<'a>(row: Element<'a, Message>) -> Element<'a, Message> {
    let arrow = widget::container(crate::ui_controls::passive_icon(
        Icon::Open.handle(),
        design::COMPACT_ICON_SIZE,
    ))
    .padding(iced::Padding {
        right: space::S,
        ..iced::Padding::ZERO
    })
    .width(Length::Fill)
    .height(Length::Fill)
    .align_x(iced::alignment::Horizontal::Right)
    .align_y(iced::alignment::Vertical::Center);
    super::hover::over(row, arrow)
}

/// How many finished subagents are listed before they fold behind one row.
const FOLD_AFTER: usize = 3;

/// The control IDs of a subagent's row in the Agents section, of its Stop
/// control there, and of the row finished subagents fold behind.
pub(super) fn row_control(id: &str) -> String {
    format!("chat-agent-{id}")
}

pub(super) fn stop_control(id: &str) -> String {
    format!("chat-agent-stop-{id}")
}

pub(super) const FINISHED_CONTROL: &str = "chat-agents-finished";

/// The control ID of the row that lists more of a side of the fold.
pub(super) fn more_control(folded: bool) -> &'static str {
    if folded {
        "chat-agents-more-finished"
    } else {
        "chat-agents-more"
    }
}

/// How many subagents each side of the fold lists at first, and how many
/// more each press of its "Show more" row adds.
pub(super) const PAGE: usize = 50;

/// The control IDs of the bar over the composer while a subagent's
/// transcript is shown: its way back to the conversation and its Stop
/// control.
pub(super) const BACK_CONTROL: &str = "chat-subagent-back";
pub(super) const HEADER_STOP_CONTROL: &str = "chat-subagent-stop";

/// How many characters of two names have to read the same for them to be
/// namesakes, told apart by their numbers.
pub(super) const NAMESAKE_CHARS: usize = 24;

/// From these widths of the subagent bar, see [`BarFit`]. Below the first, a
/// pane beside an open inspector, the room goes to the subagent's name and
/// state.
const BAR_NORMAL_WIDTH: f32 = 380.0;
const BAR_ROOMY_WIDTH: f32 = 600.0;

/// How wide the subagent's name stays on its bar however much its state has
/// to say: a few words of it, enough to tell which subagent it is.
const NAME_KEEPS: f32 = 96.0;

/// A subagent's `name` on one line set as `line` sets it, then the number it
/// goes by among agents of that name, `ordinal`, where that is not 1. The
/// name fades where the line runs short, or past [`CHILD_LABEL_CHARS`]
/// characters; the number, which is what tells the agent apart, always
/// shows.
fn numbered_name<'a>(
    line: fn(Cow<'a, str>) -> crate::ui_controls::FadeText<'a>,
    name: Cow<'a, str>,
    ordinal: usize,
) -> Element<'a, Message> {
    let name = line(name).limit(CHILD_LABEL_CHARS);
    match ordinal {
        1 => name.into(),
        ordinal => crate::ui_controls::trailing(name, line(ordinal.to_string().into()), space::XS),
    }
}

/// How many characters of how a subagent stands, such as what it waits on,
/// its bar shows before the rest fades.
const STATE_CHARS: usize = 60;

/// What a name shows of `name` before any number: the name itself, or its
/// first [`NAMESAKE_CHARS`] characters, which are then marked as cut. Two
/// names that read the same there are namesakes, so two tasks that start
/// alike are told apart by their numbers.
fn namesake(name: &str) -> (&str, bool) {
    match name.char_indices().nth(NAMESAKE_CHARS) {
        Some((end, _)) => (name[..end].trim_end(), true),
        None => (name, false),
    }
}

/// The number each child's name carries, so two Explore agents read
/// "Explore" and "Explore 2", and so do two tasks that start alike. A child
/// keeps its number from the publication it first appears in under that
/// name: re-sorting the list, trimming older children or renaming another
/// child never renumbers it.
///
/// The host does not number children, and its trimmed snapshot cannot say
/// which names were taken before, so the pane remembers what it has seen.
#[derive(Default)]
pub(super) struct Ordinals(HashMap<String, AssignedName>);

struct AssignedName {
    source: String,
    plain: Option<String>,
    ordinal: usize,
}

impl AssignedName {
    fn display(&self) -> &str {
        self.plain.as_deref().unwrap_or(&self.source)
    }
}

impl Ordinals {
    /// Record each installed publication. Unchanged names cost one lookup
    /// each; only a new or renamed child pays for assigning a number.
    pub fn observe(&mut self, children: &[chat::Subagent]) {
        if children.len() == self.0.len() && children.iter().all(|child| self.get(child).is_some())
        {
            return;
        }
        let sources: HashMap<_, _> = children
            .iter()
            .map(|child| (child.id.as_str(), Runtime::native_child_name_source(child)))
            .collect();
        // A child that left or changed its display name frees its number.
        self.0.retain(|id, name| {
            sources.get(id.as_str()).is_some_and(|&source| {
                if source == name.source {
                    return true;
                }
                let plain = reasoning::one_line(source);
                if plain != name.display() {
                    return false;
                }
                name.source = source.to_owned();
                name.plain = owned_name(plain);
                true
            })
        });
        let unassigned: Vec<_> = children
            .iter()
            .filter(|child| !self.0.contains_key(&child.id))
            .map(|child| {
                let source = sources[child.id.as_str()];
                (child.id.as_str(), source, reasoning::one_line(source))
            })
            .collect();
        let mut taken: HashMap<(String, bool), HashSet<usize>> = HashMap::new();
        let namesake = |name: &str| {
            let (shown, cut) = namesake(name);
            (shown.to_owned(), cut)
        };
        for name in self.0.values() {
            taken
                .entry(namesake(name.display()))
                .or_default()
                .insert(name.ordinal);
        }
        let literal: HashSet<_> = self
            .0
            .values()
            .map(AssignedName::display)
            .chain(unassigned.iter().map(|(_, _, name)| name.as_ref()))
            .collect();
        let mut assigned = Vec::with_capacity(unassigned.len());
        for (_, _, name) in &unassigned {
            let taken = taken.entry(namesake(name.as_ref())).or_default();
            // Skip a number another child already carries in its own name,
            // so a second Explore beside a real "Explore 2" reads "Explore 3".
            let ordinal = (1..)
                .find(|ordinal| {
                    !taken.contains(ordinal)
                        && (*ordinal == 1
                            || !literal.contains(format!("{name} {ordinal}").as_str()))
                })
                .unwrap_or(1);
            taken.insert(ordinal);
            assigned.push(ordinal);
        }
        for ((id, source, name), ordinal) in unassigned.into_iter().zip(assigned) {
            self.0.insert(
                id.to_owned(),
                AssignedName {
                    source: source.to_owned(),
                    plain: owned_name(name),
                    ordinal,
                },
            );
        }
    }

    fn get(&self, child: &chat::Subagent) -> Option<&AssignedName> {
        self.0
            .get(&child.id)
            .filter(|name| name.source == Runtime::native_child_name_source(child))
    }

    fn name<'a>(&'a self, child: &'a chat::Subagent) -> Cow<'a, str> {
        match self.get(child) {
            Some(name) => Cow::Borrowed(name.display()),
            None => reasoning::one_line(Runtime::native_child_name_source(child)),
        }
    }
}

fn owned_name(name: Cow<'_, str>) -> Option<String> {
    match name {
        Cow::Borrowed(_) => None,
        Cow::Owned(name) => Some(name),
    }
}

/// The number `child` goes by among children of its name, 1 for the first.
/// A publication the pane has not installed yet, such as one a test built
/// in place, numbers by earlier namesakes.
fn child_ordinal(
    children: &[chat::Subagent],
    ordinals: &Ordinals,
    child: &chat::Subagent,
) -> usize {
    ordinals.get(child).map_or_else(
        || {
            let name = ordinals.name(child);
            let same = namesake(&name);
            1 + children
                .iter()
                .take_while(|other| other.id != child.id)
                .filter(|other| namesake(&ordinals.name(other)) == same)
                .count()
        },
        |name| name.ordinal,
    )
}

/// `child`'s name as it is listed among `children`, cut to `limit`
/// characters before its number so the number always shows.
pub(super) fn child_label<'a>(
    children: &[chat::Subagent],
    ordinals: &'a Ordinals,
    child: &'a chat::Subagent,
    limit: usize,
) -> Cow<'a, str> {
    let name = ordinals.name(child);
    let ordinal = child_ordinal(children, ordinals, child);
    let cut = name.chars().nth(limit).is_some();
    match (ordinal, cut) {
        (1, false) => name,
        (1, true) => Cow::Owned(Runtime::short_description(&name, limit)),
        (ordinal, _) => Cow::Owned(format!(
            "{} {ordinal}",
            Runtime::short_description(&name, limit)
        )),
    }
}

/// When a child's transcript shows it starting, in Unix milliseconds.
fn first_activity(child: &chat::Subagent) -> Option<u64> {
    child
        .items
        .iter()
        .find_map(|item| item.started_at.or(item.at))
}

/// When a child last did anything its own transcript shows, in Unix
/// milliseconds. A child whose transcript was trimmed away shows nothing.
fn last_worked(child: &chat::Subagent) -> Option<u64> {
    child
        .items
        .iter()
        .rev()
        .find_map(|item| item.at.or(item.started_at))
}

/// When each child last reported to the conversation, in Unix
/// milliseconds, under the ID it is listed by.
type Reports<'a> = HashMap<&'a str, u64>;

/// When a child last did anything its transcript or its report shows, so a
/// finished child whose transcript was trimmed away is still dated by the
/// report it sent.
fn last_activity(child: &chat::Subagent, reports: &Reports<'_>) -> Option<u64> {
    last_worked(child).max(reports.get(child.id.as_str()).copied())
}

/// An agent the Agents section lists: a subagent the provider runs within
/// the conversation, whose transcript opens in its place, or an agent the
/// conversation started through cagents, which works in a pane of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Entry<'a> {
    Subagent(&'a chat::Subagent),
    Agent(&'a Child),
}

impl<'a> Entry<'a> {
    fn section(self) -> Section {
        match self {
            Self::Subagent(child) => Section::of(child),
            Self::Agent(child) => Section::of_agent(child),
        }
    }

    /// What the pointer's hold knows the row by: a subagent's ID, or the
    /// agent's, marked so that neither can be taken for the other.
    fn key(self) -> Cow<'a, str> {
        match self {
            Self::Subagent(child) => Cow::Borrowed(&child.id),
            Self::Agent(child) => Cow::Owned(format!("agent:{}", child.agent)),
        }
    }

    /// The control ID of its row.
    fn control(self) -> String {
        match self {
            Self::Subagent(child) => row_control(&child.id),
            Self::Agent(child) => started_control(child),
        }
    }

    /// Whether its row can be pressed, which one of a closed agent can if it
    /// `reopens`.
    fn opens(self, reopens: &dyn Fn(crate::model::AgentId) -> bool) -> bool {
        match self {
            Self::Subagent(_) => true,
            Self::Agent(child) => !child.closed || reopens(child.agent),
        }
    }

    /// Whether it is still going.
    fn is_live(self) -> bool {
        match self {
            // As its section and the status line read it.
            Self::Subagent(child) => child.phase().is_live(),
            Self::Agent(child) => agent_live(child),
        }
    }
}

/// Everything the Agents section lists, in one index: the conversation's
/// subagents, then the agents it started.
#[derive(Debug, Clone, Copy)]
struct Sources<'a> {
    subagents: &'a [chat::Subagent],
    agents: &'a [Child],
}

impl<'a> Sources<'a> {
    fn len(self) -> usize {
        self.subagents.len() + self.agents.len()
    }

    fn entry(self, index: usize) -> Entry<'a> {
        match self.subagents.get(index) {
            Some(child) => Entry::Subagent(child),
            None => Entry::Agent(&self.agents[index - self.subagents.len()]),
        }
    }

    fn entries(self) -> impl Iterator<Item = Entry<'a>> {
        self.subagents
            .iter()
            .map(Entry::Subagent)
            .chain(self.agents.iter().map(Entry::Agent))
    }

    /// How recently the entry at `index` arrived, higher being newer: the
    /// provider lists its subagents oldest first, and the daemon the
    /// conversation's own agents newest first.
    fn recency(self, index: usize) -> usize {
        match index.checked_sub(self.subagents.len()) {
            None => index,
            Some(agent) => self.len() - 1 - agent,
        }
    }
}

/// What the Agents section calls `count` of its entries: subagents while
/// the provider's are all it lists; with agents the conversation started
/// beside them, its helpers are all agents.
fn agents_noun(started: bool, count: usize) -> &'static str {
    match (started, count == 1) {
        (false, true) => "subagent",
        (false, false) => "subagents",
        (true, true) => "agent",
        (true, false) => "agents",
    }
}

/// Whether an agent the conversation started is still going: accepted,
/// running or waiting for an answer, and not closed.
fn agent_live(child: &Child) -> bool {
    use crate::agent_execution::State;
    !child.closed
        && matches!(
            child.run.state,
            State::Accepted | State::Running | State::Waiting
        )
}

/// When `entry` is dated for its place in its section: a working one by
/// when it started, any other by when it last did something, in Unix
/// milliseconds.
fn entry_time(entry: Entry<'_>, section: Section, reports: &Reports<'_>) -> Option<u64> {
    match entry {
        Entry::Subagent(child) => match section {
            Section::Working => first_activity(child),
            _ => last_activity(child, reports),
        },
        Entry::Agent(child) => {
            let run = &child.run;
            let started = run.started_ms.unwrap_or(run.accepted_ms);
            Some(match section {
                Section::Working => started,
                _ => run.finished_ms.unwrap_or(started),
            })
        }
    }
}

/// `sources` as the section lists them: by [`Section`], and within each
/// the newest first, a working one by when it started and any other by
/// when it last did something. A subagent its transcript cannot date
/// follows those it can, and the later of two the provider listed leads.
fn ordered(sources: Sources<'_>, reports: &Reports<'_>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..sources.len()).collect();
    order.sort_by_cached_key(|&index| {
        let entry = sources.entry(index);
        let section = entry.section();
        let at = entry_time(entry, section, reports);
        (
            section,
            std::cmp::Reverse(at),
            std::cmp::Reverse(sources.recency(index)),
        )
    });
    order
}

/// Where each entry goes in the Agents section, by its index in
/// [`Sources`]: [`Rows`] before the pointer holds them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Order {
    top: Vec<usize>,
    folded: Vec<usize>,
}

impl Order {
    fn of(sources: Sources<'_>, reports: &Reports<'_>) -> Self {
        let ordered = ordered(sources, reports);
        let folds = |&index: &usize| sources.entry(index).section().folds();
        if ordered.iter().filter(|index| folds(index)).count() > FOLD_AFTER {
            let (folded, top) = ordered.into_iter().partition(folds);
            Self { top, folded }
        } else {
            Self {
                top: ordered,
                folded: Vec::new(),
            }
        }
    }
}

/// The Agents section's order and count, read once for each publication
/// and each listing of the agents the conversation started, rather than
/// for each frame: sorting every agent, and searching the conversation for
/// reports that date them, would otherwise cost every frame the inspector
/// is drawn in, which a working subagent makes several a second. See
/// [`super::status::Memo`] for the same pattern.
#[derive(Debug, Default)]
pub(super) struct Memo {
    /// The publication read; a weak reference pins its identity without
    /// keeping its transcript.
    source: std::sync::Weak<Snapshot>,
    /// The addresses reports were matched by, which can arrive after the
    /// publication they date.
    addresses: crate::chat::client::AgentAddresses,
    /// The agents the conversation started, as last listed.
    activity: Arc<crate::app::chat_activity::Listing>,
    order: Order,
    count: Option<(usize, bool, String)>,
    /// Each entry's [`Entry::key`], by its index in [`Sources`].
    keys: Vec<String>,
    /// Where each entry is, by its key, built when the pointer first holds
    /// the rows.
    positions: Option<HashMap<String, usize>>,
    /// How many readings were taken, to show a frame takes none.
    #[cfg(test)]
    builds: usize,
}

impl Memo {
    fn refresh(&mut self, runtime: &Runtime) {
        if self.source.as_ptr() == Arc::as_ptr(&runtime.snapshot)
            && Arc::ptr_eq(&self.addresses, &runtime.agent_addresses)
            && Arc::ptr_eq(&self.activity, &runtime.activity)
        {
            return;
        }
        let sources = runtime.agent_sources();
        // Only subagents' work that is over and that their own transcripts
        // cannot date needs the conversation searched for their reports.
        let reports = if sources
            .subagents
            .iter()
            .any(|child| Section::of(child).folds() && last_worked(child).is_none())
        {
            runtime.child_reports()
        } else {
            Reports::new()
        };
        *self = Self {
            source: Arc::downgrade(&runtime.snapshot),
            addresses: runtime.agent_addresses.clone(),
            activity: runtime.activity.clone(),
            order: Order::of(sources, &reports),
            count: count(sources),
            keys: sources
                .entries()
                .map(|entry| entry.key().into_owned())
                .collect(),
            positions: None,
            #[cfg(test)]
            builds: self.builds + 1,
        };
    }
}

/// The Agents section's count and what it means; see
/// [`Runtime::agents_count`].
fn count(sources: Sources<'_>) -> Option<(usize, bool, String)> {
    let live = sources.entries().filter(|entry| entry.is_live()).count();
    let attention = sources
        .entries()
        .filter(|entry| entry.section() == Section::Attention)
        .count();
    let agents = |count: usize| agents_noun(!sources.agents.is_empty(), count);
    let need = |count: usize| if count == 1 { "needs" } else { "need" };
    match (live, attention) {
        (0, 0) => None,
        (0, attention) => Some((
            attention,
            true,
            format!(
                "{attention} {} {} attention",
                agents(attention),
                need(attention)
            ),
        )),
        (live, 0) => Some((live, false, format!("{live} {} running", agents(live)))),
        (live, attention) => Some((
            live,
            true,
            format!(
                "{live} {} running, {attention} {} attention",
                agents(live),
                need(attention)
            ),
        )),
    }
}

/// What the Agents section lists: the rows above the fold, then the
/// finished agents folded behind one row, empty when there are few
/// enough of them to be listed above it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Rows<'a> {
    pub top: Vec<Entry<'a>>,
    pub folded: Vec<Entry<'a>>,
}

impl<'a> Rows<'a> {
    #[cfg(test)]
    fn of(children: &'a [chat::Subagent], reports: &Reports<'_>, hold: Option<&Hold>) -> Self {
        let sources = Sources {
            subagents: children,
            agents: &[],
        };
        let keys: Vec<String> = sources
            .entries()
            .map(|entry| entry.key().into_owned())
            .collect();
        let positions: HashMap<&str, usize> = keys
            .iter()
            .enumerate()
            .map(|(index, key)| (key.as_str(), index))
            .collect();
        Self::arrange(sources, &Order::of(sources, reports), &keys, hold, |key| {
            positions.get(key).copied()
        })
    }

    /// `sources` in their `order`, with the rows `hold` keeps where it
    /// keeps them; `keys` names each entry for the hold, by its index, and
    /// `position` finds a held entry's index by its key.
    fn arrange(
        sources: Sources<'a>,
        order: &Order,
        keys: &[String],
        hold: Option<&Hold>,
        position: impl Fn(&str) -> Option<usize>,
    ) -> Self {
        let entries = |indices: Vec<usize>| -> Vec<Entry<'a>> {
            indices
                .into_iter()
                .map(|index| sources.entry(index))
                .collect()
        };
        let Some(hold) = hold else {
            return Self {
                top: entries(order.top.clone()),
                folded: entries(order.folded.clone()),
            };
        };
        // Held rows keep their places, whatever has become of them; what
        // arrived since follows them. A held row stays on its side of the
        // fold, so finishing never moves a row from under the pointer.
        // Each entry goes by its index, with the key the hold knows it by.
        let find = |key: &String| position(key).map(|index| (index, &keys[index]));
        fn key<'x>(entry: &'x (usize, &String)) -> &'x String {
            entry.1
        }
        let keyed = |indices: &[usize], other: &crate::interaction::hover_hold::Held<String>| {
            indices
                .iter()
                .map(|&index| (index, &keys[index]))
                .filter(|(_, key)| !other.contains(key))
                .collect::<Vec<_>>()
        };
        let top = hold.top.arrange(find, keyed(&order.top, &hold.folded), key);
        let above: HashSet<usize> = top.iter().map(|(index, _)| *index).collect();
        let folded = hold
            .folded
            .arrange(find, keyed(&order.folded, &hold.top), key)
            .into_iter()
            .filter(|(index, _)| !above.contains(index));
        Self {
            top: entries(top.into_iter().map(|(index, _)| index).collect()),
            folded: entries(folded.map(|(index, _)| index).collect()),
        }
    }
}

/// The rows the Agents section listed, on each side of its fold, when the
/// pointer came over them, held until it leaves.
///
/// The section sorts agents by state, so one that finishes, or a new one
/// that starts, moves the rows after it. Under the pointer that would slide
/// another row beneath a click aimed at the first, so the rows stay where
/// they were until the pointer leaves, and only then settle. A held agent
/// that finished keeps its row and shows its new state; one that starts
/// meanwhile takes a row after them and is held there too.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Hold {
    top: crate::interaction::hover_hold::Held<String>,
    folded: crate::interaction::hover_hold::Held<String>,
}

impl Hold {
    fn of(rows: &Rows<'_>) -> Self {
        Self {
            top: crate::interaction::hover_hold::Held::new(keys(&rows.top)),
            folded: crate::interaction::hover_hold::Held::new(keys(&rows.folded)),
        }
    }
}

/// The hold's keys for `entries`.
fn keys(entries: &[Entry<'_>]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| entry.key().into_owned())
        .collect()
}

impl Runtime {
    /// While a subagent's transcript is open, the main conversation's own
    /// work, a question for the reader, a usage limit or a failure is marked
    /// on the way back to it, since its transcript is not there to say so.
    /// What its subagents do is in their own rows, so it is not repeated
    /// here. It is the conversation's own status, so a usage limit reads
    /// as one rather than as a bare error.
    pub(super) fn parent_tab_state(&self) -> Option<(Icon, String)> {
        let (glyph, label) = self.own_conversation_status();
        match glyph? {
            Icon::AgentWorking if self.snapshot.busy => Some((Icon::AgentWorking, label)),
            glyph
                if (self.snapshot.waiting || !self.snapshot.requests.is_empty())
                    && crate::sidebar::AttentionState::of_glyph(glyph)
                        .is_some_and(crate::sidebar::AttentionState::waits_on_user) =>
            {
                Some((glyph, label))
            }
            glyph @ (Icon::Warning | Icon::Error | Icon::UsageLimit) => Some((glyph, label)),
            _ => None,
        }
    }

    /// The name a child goes by wherever it is listed, numbered when it
    /// shares that name with another child. See [`Ordinals`].
    pub(super) fn child_label<'a>(
        &'a self,
        child: &'a chat::Subagent,
        limit: usize,
    ) -> Cow<'a, str> {
        child_label(&self.snapshot.subagents, &self.child_ordinals, child, limit)
    }

    pub(super) fn child_name<'a>(&'a self, child: &'a chat::Subagent) -> Cow<'a, str> {
        self.child_ordinals.name(child)
    }

    /// The number `child` goes by among children of its name; see
    /// [`Self::child_label`].
    pub(super) fn child_ordinal(&self, child: &chat::Subagent) -> usize {
        child_ordinal(&self.snapshot.subagents, &self.child_ordinals, child)
    }

    /// The child whose transcript is shown, while one is.
    pub(super) fn selected_child(&self) -> Option<&chat::Subagent> {
        let id = self.selected_subagent.as_deref()?;
        self.snapshot.subagents.iter().find(|child| child.id == id)
    }

    /// Whether `child` can be stopped on its own: it is still going, which
    /// one waiting on its own background work is too, and the provider can
    /// stop one subagent while the conversation carries on.
    pub(super) fn stoppable(&self, child: &chat::Subagent) -> bool {
        child.is_live() && self.snapshot.capabilities.stop_subagent
    }

    /// What the Agents section lists: the conversation's subagents and the
    /// agents it started.
    fn agent_sources(&self) -> Sources<'_> {
        Sources {
            subagents: &self.snapshot.subagents,
            agents: &self.activity.children,
        }
    }

    /// The agents the Agents section lists now, in order, held where the
    /// pointer holds them.
    fn agent_rows(&self) -> Rows<'_> {
        let mut memo = self.agents_memo.borrow_mut();
        memo.refresh(self);
        let memo = &mut *memo;
        let hold = self.agents_hold.as_ref();
        if hold.is_some() && memo.positions.is_none() {
            memo.positions = Some(
                memo.keys
                    .iter()
                    .enumerate()
                    .map(|(index, key)| (key.clone(), index))
                    .collect(),
            );
        }
        let positions = memo.positions.as_ref();
        Rows::arrange(self.agent_sources(), &memo.order, &memo.keys, hold, |key| {
            positions.and_then(|positions| positions.get(key).copied())
        })
    }

    /// When each child last reported to the conversation, under the ID the
    /// child is listed by: a report names its sender as the provider
    /// addresses it.
    fn child_reports(&self) -> Reports<'_> {
        let mut reports = Reports::new();
        for item in self.snapshot.items.iter().rev() {
            if let ItemContent::Delivery {
                kind: chat::DeliveryKind::Report,
                sender,
                ..
            } = &item.content
                && !sender.is_empty()
                && let Some(at) = item.at.or(item.started_at)
            {
                let listed = self
                    .agent_addresses
                    .get(sender)
                    .map_or(sender.as_str(), String::as_str);
                reports.entry(listed).or_insert(at);
            }
        }
        reports
    }

    /// The rows the Agents section shows now, to hold while the pointer
    /// rests on them; see [`Hold`].
    pub(super) fn agents_now(&self) -> Hold {
        Hold::of(&self.agent_rows())
    }

    /// Holds, after the rows already held, any the section shows that the
    /// pointer's hold does not keep yet, such as a subagent that started
    /// while the pointer rested on the section, so it keeps that row
    /// whatever becomes of it until the pointer leaves. Runs as each
    /// publication is installed.
    pub(super) fn follow_agents_hold(&mut self) {
        if self.agents_hold.is_none() {
            return;
        }
        let rows = self.agent_rows();
        let (top, folded) = (keys(&rows.top), keys(&rows.folded));
        if let Some(hold) = self.agents_hold.as_mut() {
            hold.top.extend(top);
            hold.folded.extend(folded);
        }
    }

    /// Ends the pointer's hold on the Agents section's rows; see [`Hold`].
    pub(in crate::app) fn release_agents_hold(&mut self) {
        self.agents_hold = None;
    }

    /// Whether the inspector has agents to list.
    pub(in crate::app) fn lists_agents(&self) -> bool {
        !self.snapshot.subagents.is_empty() || !self.activity.children.is_empty()
    }

    /// The agents and automations this conversation set going through
    /// cagents, as the daemon last listed them.
    pub(in crate::app) fn set_activity(
        &mut self,
        activity: Arc<crate::app::chat_activity::Listing>,
    ) {
        self.activity = activity;
        // An agent that started under a resting pointer keeps the row it
        // appeared in until the pointer leaves.
        self.follow_agents_hold();
    }

    /// The Agents section's count and what it means: how many subagents are
    /// live, in the attention tone while one needs the reader, or, with none
    /// live, how many need the reader. Nothing once all of them are over.
    pub(in crate::app) fn agents_count(&self) -> Option<(usize, bool, String)> {
        let mut memo = self.agents_memo.borrow_mut();
        memo.refresh(self);
        memo.count.clone()
    }

    /// What people call `model` on `provider`, from this conversation's own
    /// model list (for its provider) and the cached provider catalogs.
    pub(super) fn model_display_name(&self, provider: Provider, model: &str) -> String {
        let catalogs = self.model_catalogs.borrow();
        let own = if provider == self.session.launch.provider {
            self.snapshot.models.as_slice()
        } else {
            &[]
        };
        catalogs.label_with(provider, model, own).into_owned()
    }

    /// The `model` an agent runs on, when it is reported and is not the
    /// conversation's own, by the name the model picker gives it.
    fn other_model(&self, model: Option<&str>) -> Option<String> {
        let model = model.map(str::trim)?;
        if model.is_empty() {
            return None;
        }
        let snapshot = &self.snapshot;
        let names = |name: &str| name.eq_ignore_ascii_case(model);
        let own = snapshot.active_model.as_ref().is_some_and(|active| {
            names(&active.id)
                || names(&active.label)
                || active.aliases.iter().any(|alias| names(alias))
                // A family alias, such as Claude's `opus`, names the
                // concrete model whose ID carries it.
                || active
                    .id
                    .to_ascii_lowercase()
                    .split(['-', '.', '[', ']'])
                    .any(|part| part == model.to_ascii_lowercase())
        }) || snapshot.selected_model.as_deref().is_some_and(names);
        if own {
            return None;
        }
        Some(self.model_display_name(self.session.launch.provider, model))
    }

    /// Whether the Agents section's rows show their providers' marks: while
    /// it lists agents started through cagents, which can be any provider's.
    /// The conversation's own subagents alone need none.
    fn marks_providers(&self) -> bool {
        !self.activity.children.is_empty()
    }

    /// An agent's row: `label` after its `provider`'s mark, where the rows
    /// show them, which `tip` explains as it does the name, ended by how it
    /// stands, as a sidebar row is.
    fn list_row<'a>(
        &self,
        provider: Provider,
        tip: String,
        label: Element<'a, Message>,
        state: Icon,
    ) -> crate::ui_controls::ListRow<'a, Message> {
        let mut row = crate::ui_controls::list_row(None, "").label(label).dense();
        if self.marks_providers() {
            row = row.icon_element(crate::interaction::tooltip(
                crate::ui_controls::passive_icon(
                    crate::ui_controls::provider_icon(provider),
                    design::LEADING_ICON_SIZE,
                ),
                tip,
            ));
        }
        match state_mark(state) {
            Some(mark) => row.marks(mark),
            None => row,
        }
    }

    /// One subagent's row in the Agents section: its name, where it differs
    /// its model, and its state's glyph. Pressed, it opens the
    /// subagent's transcript; a live one offers Stop over its end, which
    /// `available` enables.
    fn agent_row<'a>(&'a self, child: &'a chat::Subagent, available: bool) -> Element<'a, Message> {
        let target = self.target;
        let selected = self.selected_subagent.as_deref();
        let label = self.child_label(child, CHILD_LABEL_CHARS);
        let description = self.child_description(child, &label);
        let name = numbered_name(
            crate::ui_controls::fade_text,
            self.child_name(child),
            self.child_ordinal(child),
        );
        let name = crate::interaction::tooltip(name, description.clone());
        let model = self.other_model(child.model.as_deref());
        let label = with_model(name, model.as_deref());
        let provider = self.session.launch.provider;
        let mut row = self
            .list_row(
                provider,
                description.clone(),
                label,
                child_icon(child, provider),
            )
            .name(description)
            .id(card_control_id(target.card, &row_control(&child.id)))
            .selected(selected == Some(child.id.as_str()))
            .on_press(action(Action::SelectSubagent(
                target,
                Some(child.id.clone()),
            )));
        let region = crate::ui_controls::hover_reveal::Region::new();
        let stoppable = self.stoppable(child);
        if stoppable {
            row = row.hover_actions(
                crate::ui_controls::icon_button(
                    Icon::Stop,
                    crate::interaction::RichTip::new(format!(
                        "Stop {}",
                        self.child_label(child, CHILD_LABEL_CHARS)
                    ))
                    .note("The chat and its other subagents carry on"),
                )
                .dense()
                .id(card_control_id(target.card, &stop_control(&child.id)))
                .on_press_maybe(available.then(|| {
                    action(Action::Command(
                        target,
                        Command::StopSubagent {
                            id: child.id.clone(),
                        },
                    ))
                })),
                &region,
                crate::app::pane_inspector::inspector_ground,
            );
        }
        let row = self.with_keys_resting(row);
        if stoppable {
            crate::ui_controls::hover_reveal::region(row, &region)
        } else {
            row
        }
    }

    /// `entry`'s row, under the key that keeps its widget state as rows
    /// move.
    fn entry_row<'a>(
        &'a self,
        entry: Entry<'a>,
        available: bool,
        reopens: &dyn Fn(crate::model::AgentId) -> bool,
    ) -> ([u8; 32], Element<'a, Message>) {
        let key = |part: &[u8], id: &[u8]| -> [u8; 32] {
            *blake3::Hasher::new()
                .update(part)
                .update(id)
                .finalize()
                .as_bytes()
        };
        match entry {
            Entry::Subagent(child) => (
                key(b"agent\0", child.id.as_bytes()),
                self.agent_row(child, available),
            ),
            Entry::Agent(child) => (
                key(b"started\0", child.agent.as_uuid().as_bytes()),
                self.started_agent_row(child, entry.opens(reopens)),
            ),
        }
    }

    /// What the section calls `count` of the agents it lists.
    fn agents_noun(&self, count: usize) -> &'static str {
        agents_noun(!self.activity.children.is_empty(), count)
    }

    /// The row of an agent the conversation started through cagents: its
    /// provider's mark, its name, where it differs its model, and its
    /// state's glyph. Pressed, one that `opens` brings its own pane forward,
    /// reopening it if it was closed, or its prompt if it ended before that
    /// was sent; another is listed for what it did.
    fn started_agent_row<'a>(&'a self, child: &'a Child, opens: bool) -> Element<'a, Message> {
        let target = self.target;
        let (label, _) = crate::agent_execution::agent_label_parts(
            child.name.as_deref().unwrap_or_default(),
            child.task.as_deref(),
        );
        let state = coordination::state_phrase(child.run.state);
        let elsewhere = child.provider != self.session.launch.provider;
        // Another provider's agent is not on the conversation's model, even
        // where both run a model of the same name.
        let model = if elsewhere {
            child
                .model
                .as_deref()
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(|model| self.model_display_name(child.provider, model))
        } else {
            self.other_model(child.model.as_deref())
        };
        // The mark says it to the eye; the tooltip and a screen reader need
        // the provider's name.
        let provider = elsewhere.then(|| child.provider.label());
        let mut description = format!(
            "{} · {state}",
            Self::short_description(&label, CHILD_LABEL_CHARS)
        );
        if child.closed {
            description.push_str(" · closed");
        }
        for other in provider.into_iter().chain(model.as_deref()) {
            description.push_str(" · ");
            description.push_str(other);
        }
        // What it said last: its report once it succeeded, else why it
        // didn't, each cut to what the hover shows when it was read.
        let diagnostic = child.run.diagnostic.as_deref().unwrap_or_default();
        let report = &*child.run.report;
        let succeeded = child.run.state == crate::agent_execution::State::Succeeded;
        let said = if diagnostic.is_empty() || (succeeded && !report.is_empty()) {
            report
        } else {
            diagnostic
        };
        let mut tip = description.clone();
        if !said.is_empty() {
            tip.push('\n');
            tip.push_str(said);
        }
        let shown = if may_never_have_run(child) {
            "pane, or its prompt in a new chat if that was never sent"
        } else {
            "pane"
        };
        if opens {
            tip.push_str("\nOpens its ");
            tip.push_str(shown);
        }
        let name = crate::interaction::tooltip(
            crate::ui_controls::fade_text(label).limit(CHILD_LABEL_CHARS),
            tip.clone(),
        );
        let label = with_model(name, model.as_deref());
        let region = crate::ui_controls::hover_reveal::Region::new();
        let row = self
            .list_row(child.provider, tip, label, started_agent_icon(child))
            .name(if opens {
                format!("{description}, opens its {shown}")
            } else {
                description
            })
            .id(card_control_id(target.card, &started_control(child)))
            .on_press_maybe(opens.then(|| action(Action::OpenStartedAgent(target, child.agent))));
        if !opens {
            return row.into();
        }
        // Where a press leads takes the place of how it stands.
        let row = row.hover_actions(
            widget::container(crate::ui_controls::passive_icon(
                Icon::Open.handle(),
                design::COMPACT_ICON_SIZE,
            ))
            .center_x(Length::Fixed(design::list::ICON + design::list::INSET))
            .padding(iced::Padding::ZERO.right(design::list::INSET)),
            &region,
            crate::app::pane_inspector::inspector_ground,
        );
        crate::ui_controls::hover_reveal::region(row, &region)
    }

    /// The Agents section's rows, which hold still under the pointer. A
    /// row opens its subagent's transcript in the pane, and a live one
    /// offers Stop over its end while the pointer is on it or it has focus.
    /// `reopens` answers, for a closed agent's row, whether it can be reopened.
    pub(in crate::app) fn agents_view(
        &self,
        reopens: &dyn Fn(crate::model::AgentId) -> bool,
    ) -> Element<'_, Message> {
        let target = self.target;
        let available = self.composer_available(false);
        let rows = self.agent_rows();
        let key = |part: &[u8], id: &str| -> [u8; 32] {
            *blake3::Hasher::new()
                .update(part)
                .update(id.as_bytes())
                .finalize()
                .as_bytes()
        };
        let limit = self.agents_limit;
        // The rows past the limit wait behind one row that lists the next
        // page of them.
        let more = |folded: bool, side: &[Entry<'_>]| -> ([u8; 32], Element<'_, Message>) {
            let hidden = side.len() - limit;
            let next = hidden.min(PAGE);
            let page = &side[limit..limit + next];
            let control = card_control_id(target.card, more_control(folded));
            // The first of them that can have the keyboard takes it from here.
            let first = page.iter().find(|entry| entry.opens(reopens)).map_or_else(
                || control.clone(),
                |entry| card_control_id(target.card, &entry.control()),
            );
            (
                key(b"more\0", if folded { "finished" } else { "" }),
                crate::ui_controls::list_row(None, format!("Show {next} more"))
                    .trailing(end_chevron(Icon::ChevronDown))
                    .name(format!(
                        "Show {next} more {}, of {hidden} not listed",
                        self.agents_noun(next),
                    ))
                    .id(control)
                    .dense()
                    .on_press(action(Action::AgentsMore(target, first)))
                    .into(),
            )
        };
        let listed = |side: &[Entry<'_>]| side.len().min(limit);
        let mut children: Vec<_> = Vec::with_capacity(listed(&rows.top) + 2);
        children.extend(
            rows.top[..listed(&rows.top)]
                .iter()
                .map(|entry| self.entry_row(*entry, available, reopens)),
        );
        if rows.top.len() > limit {
            children.push(more(false, &rows.top));
        }
        if !rows.folded.is_empty() {
            let count = rows.folded.len();
            let shown = self.finished_agents_shown;
            children.push((
                key(b"fold\0", ""),
                crate::ui_controls::list_row(None, format!("{count} finished"))
                    .trailing(end_chevron(if shown {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    }))
                    .name(format!(
                        "{count} finished {}, {}",
                        self.agents_noun(count),
                        if shown { "shown" } else { "hidden" }
                    ))
                    .id(card_control_id(target.card, FINISHED_CONTROL))
                    .dense()
                    .on_press(action(Action::AgentsFinished(target, !shown)))
                    .into(),
            ));
            if shown {
                children.extend(
                    rows.folded[..listed(&rows.folded)]
                        .iter()
                        .map(|entry| self.entry_row(*entry, available, reopens)),
                );
                if rows.folded.len() > limit {
                    children.push(more(true, &rows.folded));
                }
            }
        }
        let list = crate::interaction::keyed_list_rows_with_spacing(children, space::XXS);
        let list = widget::container(list)
            .padding(design::list::scroll_padding(space::XS))
            .width(Length::Fill);
        crate::interaction::hover_region(list, self.agents_hold.is_some(), move |over| {
            action(Action::AgentsHover(target, over))
        })
    }

    /// How the subagent whose transcript is shown stands, in the words its
    /// bar says it: the state every row and tab gives it, what it waits on
    /// where that is the reader (its permission, an answer or a usage
    /// limit), or how it ended; and whether that asks something of the
    /// reader, which the bar marks in the warning ink.
    pub(super) fn subagent_state(&self, child: &chat::Subagent) -> (String, bool) {
        if child.is_running()
            && (child.waiting || child_usage_limit(child, self.session.launch.provider))
        {
            let detail = child.detail.trim();
            let words = match chat::failure::Failure::parse(self.session.launch.provider, detail) {
                Some(_) if !detail.is_empty() => self.child_failure_words(child, detail),
                _ if !detail.is_empty() => Self::shown_whole(detail),
                _ => self.native_child_status(child).to_owned(),
            };
            return (words, true);
        }
        if let Some(error) = self.child_error(child) {
            return (self.child_failure_words(child, error), false);
        }
        if child.is_running() {
            return (view::items_activity(&child.items).to_owned(), false);
        }
        if child.is_live() {
            return (self.native_child_status(child).to_owned(), false);
        }
        (self.child_outcome(child), false)
    }

    /// The bar over the composer while a subagent's transcript is shown in
    /// the conversation's place: the way back to the conversation, which
    /// Escape takes too and which is marked while the conversation itself
    /// needs the reader; which subagent it is and how it stands, with the
    /// time it has been at work while it still is; and its Stop while it can
    /// be stopped, which `available` enables.
    ///
    /// It sits where the reader's hands already are, on the composer's own
    /// surface above any queue, as the queue's heading does, so the two read
    /// as one place rather than two strips. The composer below it still
    /// writes to the main agent, as its placeholder says.
    ///
    /// It is laid out for the room the composer actually has, which an
    /// inspector beside the transcript narrows: words give way to their
    /// glyphs, and the subagent's name fades, before its state does.
    pub(super) fn subagent_bar(&self, available: bool) -> Option<Element<'_, Message>> {
        self.selected_child()?;
        Some(
            crate::ui_controls::responsive(move |size| {
                self.subagent_bar_at(size.width, available)
                    .unwrap_or_else(|| widget::Space::new().into())
            })
            .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
            .into(),
        )
    }

    /// [`Self::subagent_bar`] laid out `width` wide.
    pub(super) fn subagent_bar_at(
        &self,
        width: f32,
        available: bool,
    ) -> Option<Element<'_, Message>> {
        let child = self.selected_child()?;
        let target = self.target;
        let label = self.child_label(child, CHILD_LABEL_CHARS);
        let description = self.child_description(child, &label);
        let parent = self.parent_tab_state();
        let fit = BarFit::for_width(width);
        let child_glyph = child_icon(child, self.session.launch.provider);
        let (state, asks) = self.subagent_state(child);
        // While the subagent waits on the reader, what it waits for takes
        // the room its time would.
        let elapsed = (child.is_live() && !asks)
            .then(|| view::agent_elapsed(child, &self.shared_source_clock))
            .flatten();

        // The way back leads: where a reader looks for it, and away from the
        // composer's own Stop below the bar's end.
        let mut back = vec![crate::ui_controls::passive_icon(
            Icon::ChevronLeft,
            design::COMPACT_ICON_SIZE,
        )];
        back.push(
            design::heading(if fit >= BarFit::Roomy {
                "Back to the chat"
            } else {
                "Back"
            })
            .wrapping(iced::widget::text::Wrapping::None)
            .into(),
        );
        // Show at most one spinner on the bar: when both the conversation and
        // the open subagent are working, keep only the subagent's spinner and
        // still show non-working attention marks (waiting, error, limit) on Back.
        if let Some((glyph, _)) = &parent
            && !(*glyph == Icon::AgentWorking && child_glyph == Icon::AgentWorking)
        {
            back.push(crate::sidebar::status_glyph(
                *glyph,
                design::COMPACT_ICON_SIZE,
            ));
        }
        if fit >= BarFit::Normal {
            back.push(crate::interaction::key_caps(
                &crate::interaction::KeyChord::new("Escape"),
            ));
        }
        let back = widget::button::custom(
            widget::container(
                widget::row::with_children(back)
                    .spacing(space::XS)
                    .align_y(Alignment::Center),
            )
            .class(design::transparent())
            .center_y(Length::Fill),
        )
        .name(match &parent {
            Some((_, state)) => format!("Back to the chat: {state}"),
            None => "Back to the chat".to_owned(),
        })
        .id(card_control_id(target.card, BACK_CONTROL))
        .class(crate::ui_controls::button::soft_class())
        .padding([0.0, space::S])
        .height(design::DENSE_ROW_HEIGHT)
        .on_press(action(Action::SelectSubagent(target, None)));
        let mut tip = crate::interaction::RichTip::new("Back to the chat").shortcut("Escape");
        let goes_to = "Messages you write go to the main agent";
        // The name says how the chat stands.
        let unsaid = crate::interaction::TipBody::from(tip.clone().note(goes_to))
            .description()
            .unwrap_or_default();
        if let Some((_, state)) = &parent {
            tip = tip.note(format!("The chat: {state}"));
        }
        tip = tip.note(goes_to);
        let mut row = vec![crate::interaction::tooltip_described(back, tip, unsaid)];

        // Whose transcript it is: that it is a subagent's, its state's glyph,
        // its name, which fades where the bar runs short, then how it
        // stands, which stays whole beside it.
        let state = crate::ui_controls::FadeText::caption(state)
            .limit(STATE_CHARS)
            .class(cosmic::theme::Text::Custom(if asks {
                design::warning_text
            } else {
                design::timeline_text
            }));
        // The time stays whole; what the state says gives way before it.
        let status: Element<'_, Message> = match elapsed {
            Some(elapsed) => crate::ui_controls::trailing(
                state,
                widget::row![
                    design::caption("·").class(cosmic::theme::Text::Custom(design::timeline_text)),
                    elapsed.view(),
                ]
                .spacing(space::XS)
                .align_y(Alignment::Center),
                space::XS,
            ),
            None => state.into(),
        };
        let named = widget::row![
            crate::sidebar::status_glyph(child_glyph, design::COMPACT_ICON_SIZE),
            crate::ui_controls::trailing_keeping(
                numbered_name(
                    crate::ui_controls::FadeText::heading,
                    self.child_name(child),
                    self.child_ordinal(child),
                ),
                status,
                space::S,
                NAME_KEEPS,
            ),
        ]
        .spacing(space::XS + space::XXS)
        .align_y(Alignment::Center);
        // "Subagent" says whose transcript this is where the bar has room
        // for it after the state, and drops out whole before the state
        // fades: what the subagent waits for matters more.
        let identity: Element<'_, Message> = if fit >= BarFit::Normal {
            crate::ui_controls::trailing(
                crate::ui_controls::FadeText::caption("Subagent")
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .least(f32::INFINITY),
                named,
                space::XS + space::XXS,
            )
        } else {
            named.into()
        };
        // Whose transcript it is says the rest to a pointer that rests on
        // it, and to assistive technology as its name.
        row.push(crate::interaction::tooltip(
            crate::ui_controls::labelled(
                widget::container(identity)
                    .padding([0.0, step::GAP_XS])
                    .width(Length::Fill),
                description.clone(),
            ),
            description,
        ));

        // Its Stop says so in words at every width, so it is not taken for
        // the composer's, which stops the whole turn, just below it.
        if self.stoppable(child) {
            const CARRY_ON: &str = "The chat and its other subagents carry on";
            let mut button = crate::ui_controls::button::quiet("Stop")
                .icon(Icon::Stop)
                .compact()
                .name(format!("Stop {label}"))
                .description(CARRY_ON)
                .id(card_control_id(target.card, HEADER_STOP_CONTROL));
            if available {
                button = button.on_press(action(Action::Command(
                    target,
                    Command::StopSubagent {
                        id: child.id.clone(),
                    },
                )));
            }
            let stop = crate::interaction::tooltip(
                button,
                crate::interaction::RichTip::new(format!("Stop {label}")).note(CARRY_ON),
            );
            row.push(stop);
        }

        Some(
            widget::row::with_children(row)
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .into(),
        )
    }
}

/// How much the subagent bar spells out at the width it is laid out at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BarFit {
    /// The way back says only "Back".
    Tight,
    /// The way back shows its key, and the bar says "Subagent" where its
    /// state leaves room.
    Normal,
    /// The way back says where it goes.
    Roomy,
}

impl BarFit {
    fn for_width(width: f32) -> Self {
        if width >= BAR_ROOMY_WIDTH {
            Self::Roomy
        } else if width >= BAR_NORMAL_WIDTH {
            Self::Normal
        } else {
            Self::Tight
        }
    }
}

impl Cagents {
    /// Opens `target`'s inspector on `section`, expanded and scrolled to,
    /// with the keyboard on its header when the keyboard asked.
    pub(super) fn show_in_inspector(
        &mut self,
        target: Target,
        section: crate::app::context_sections::Section,
    ) -> Task<Message> {
        if self.chat_runtime(target).is_none() {
            return Task::none();
        }
        let card = target.card;
        let reveal = self.reveal_context_section(card, section);
        let scroll = crate::ui_controls::reveal_at_top(
            crate::app::context_sections::section_header_id(card, section),
            crate::app::pane_inspector::card_sections_id(card),
            !crate::interaction::pointer_pressed_last(),
        )
        .map(cosmic::Action::App);
        Task::batch([reveal, scroll])
    }

    /// Escape on a pane showing a subagent's transcript goes back to the
    /// conversation, as the bar's way back does, once nothing drawn over
    /// the transcript, such as an open image, answers it first. A control
    /// that took the key, such as the composer, answers it itself.
    pub(in crate::app) fn pane_subagent_key(
        &mut self,
        event: &iced::keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        if captured || !is_escape_press(event) {
            return None;
        }
        let card = self.workspace.focused()?;
        if !self.card_holds_keyboard(card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        runtime.selected_subagent.as_ref()?;
        let target = runtime.target;
        Some((
            self.handle_chat_ui(Action::SelectSubagent(target, None)),
            Projection::Full,
        ))
    }

    /// Back in the conversation, the keyboard on the bar that went with the
    /// subagent's transcript moves to the composer rather than being lost
    /// with it.
    pub(super) fn leave_subagent_bar(card: CardId) -> Task<Message> {
        let composer = card_control_id(card, "chat-composer");
        Task::batch([BACK_CONTROL, HEADER_STOP_CONTROL].map(|control| {
            let composer = composer.clone();
            iced::widget::operation::is_focused(card_control_id(card, control))
                .then(move |focused| {
                    if focused {
                        iced::widget::operation::focus(composer.clone())
                    } else {
                        iced::Task::none()
                    }
                })
                .map(cosmic::Action::App)
        }))
    }
}

#[cfg(test)]
mod tests;
