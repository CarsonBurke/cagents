//! A conversation's subagents, as its inspector's Agents section lists
//! them, and the header above a subagent's transcript that says whose it is
//! and leads back to the conversation.
//!
//! The section groups what asks something of the reader first, then what is
//! still at work, then what finished, each newest first. Every row is one
//! line on the inspector's list grid: the state's glyph, which alone says
//! the state (#7624), the subagent's name, and its model in faint text where
//! it is not the conversation's own. Its tooltip says the rest. Finished
//! subagents fold behind one "N finished" row once there are more than a
//! few, so live work stays on top.
use super::*;
use view::{CHILD_LABEL_CHARS, CONTROL_PADDING};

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

    /// Whether the section is work that is over, which folds once there is
    /// more of it than [`FOLD_AFTER`].
    fn folds(self) -> bool {
        matches!(self, Self::Finished | Self::Earlier)
    }
}

fn rank(child: &chat::Subagent) -> u8 {
    if child.unloaded().is_some() {
        return EARLIER;
    }
    match child.status {
        // A child waiting on its own background work is alive and asks nothing
        // of anyone, so it stays with the working ones rather than in attention.
        chat::ToolStatus::Running if !child.waiting => 0,
        chat::ToolStatus::Waiting => 0,
        chat::ToolStatus::Running => 1,
        chat::ToolStatus::Failed => 2,
        // A denied child is the reader's own settled answer, not something
        // still asked of them, so it goes with the rest of the work that is over.
        _ => FINISHED,
    }
}

/// The rank of a child that finished, stopped, ended or was denied.
const FINISHED: u8 = 3;
const EARLIER: u8 = 4;

fn needs_attention(child: &chat::Subagent) -> bool {
    matches!(rank(child), 1 | 2)
}

fn child_icon(child: &chat::Subagent, provider: Provider) -> Icon {
    if child.unloaded().is_some() {
        return Icon::History;
    }
    // Stopped by a usage limit, whether it failed on it or waits it out: the
    // limit's own mark, as its conversation's tab and its transcript say.
    if (child.status == chat::ToolStatus::Failed
        || (child.status == chat::ToolStatus::Running && child.waiting))
        && chat::failure::Failure::parse(provider, &child.detail)
            .is_some_and(|failure| failure.kind == chat::failure::FailureKind::AccountLimit)
    {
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

/// The control IDs of the header over a subagent's transcript: its way back
/// to the conversation and its Stop control.
pub(super) const BACK_CONTROL: &str = "chat-subagent-back";
pub(super) const HEADER_STOP_CONTROL: &str = "chat-subagent-stop";

/// How many characters of two names have to read the same for them to be
/// namesakes, told apart by their numbers.
pub(super) const NAMESAKE_CHARS: usize = 24;

/// Below this width the header's way back says only "Back", leaving the
/// room to the subagent's name.
const BACK_LABEL_WIDTH: f32 = 520.0;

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

/// `children` as the section lists them: by [`Section`], and within each
/// the newest first, a working child by when it started and any other by
/// when it last did something. A child its transcript cannot date follows
/// those it can, and the later of two children the provider listed leads.
fn ordered(children: &[chat::Subagent], reports: &Reports<'_>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..children.len()).collect();
    order.sort_by_cached_key(|&index| {
        let child = &children[index];
        let section = Section::of(child);
        let at = match section {
            Section::Working => first_activity(child),
            _ => last_activity(child, reports),
        };
        (section, std::cmp::Reverse(at), std::cmp::Reverse(index))
    });
    order
}

/// Where each child goes in the Agents section, by its index among the
/// snapshot's children: [`Rows`] before the pointer holds them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Order {
    top: Vec<usize>,
    folded: Vec<usize>,
}

impl Order {
    fn of(children: &[chat::Subagent], reports: &Reports<'_>) -> Self {
        let ordered = ordered(children, reports);
        let folds = |&index: &usize| Section::of(&children[index]).folds();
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
/// rather than for each frame: sorting every subagent, and searching the
/// conversation for reports that date them, would otherwise cost every
/// frame the inspector is drawn in, which a working subagent makes several
/// a second. See [`super::status::Memo`] for the same pattern.
#[derive(Debug, Default)]
pub(super) struct Memo {
    /// The publication read; a weak reference pins its identity without
    /// keeping its transcript.
    source: std::sync::Weak<Snapshot>,
    /// The addresses reports were matched by, which can arrive after the
    /// publication they date.
    addresses: crate::chat::client::AgentAddresses,
    order: Order,
    count: Option<(usize, bool, String)>,
    /// Where each child is among the publication's, by ID, built when the
    /// pointer first holds the rows.
    positions: Option<HashMap<String, usize>>,
    /// How many publications were read, to show a frame reads none.
    #[cfg(test)]
    builds: usize,
}

impl Memo {
    fn refresh(&mut self, runtime: &Runtime) {
        if self.source.as_ptr() == Arc::as_ptr(&runtime.snapshot)
            && Arc::ptr_eq(&self.addresses, &runtime.agent_addresses)
        {
            return;
        }
        let children = &runtime.snapshot.subagents;
        // Only work that is over and that its own transcript cannot date
        // needs the conversation searched for its report.
        let reports = if children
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
            order: Order::of(children, &reports),
            count: count(children),
            positions: None,
            #[cfg(test)]
            builds: self.builds + 1,
        };
    }
}

/// The Agents section's count and what it means; see
/// [`Runtime::agents_count`].
fn count(children: &[chat::Subagent]) -> Option<(usize, bool, String)> {
    let live = children.iter().filter(|child| child.is_live()).count();
    let attention = children
        .iter()
        .filter(|child| needs_attention(child))
        .count();
    let subagents = |count: usize| if count == 1 { "subagent" } else { "subagents" };
    let need = |count: usize| if count == 1 { "needs" } else { "need" };
    match (live, attention) {
        (0, 0) => None,
        (0, attention) => Some((
            attention,
            true,
            format!(
                "{attention} {} {} attention",
                subagents(attention),
                need(attention)
            ),
        )),
        (live, 0) => Some((live, false, format!("{live} {} running", subagents(live)))),
        (live, attention) => Some((
            live,
            true,
            format!(
                "{live} {} running, {attention} {} attention",
                subagents(live),
                need(attention)
            ),
        )),
    }
}

/// What the Agents section lists: the rows above the fold, then the
/// finished subagents folded behind one row, empty when there are few
/// enough of them to be listed above it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Rows<'a> {
    pub top: Vec<&'a chat::Subagent>,
    pub folded: Vec<&'a chat::Subagent>,
}

impl<'a> Rows<'a> {
    #[cfg(test)]
    fn of(children: &'a [chat::Subagent], reports: &Reports<'_>, hold: Option<&Hold>) -> Self {
        let positions: HashMap<&str, usize> = children
            .iter()
            .enumerate()
            .map(|(index, child)| (child.id.as_str(), index))
            .collect();
        Self::arrange(children, &Order::of(children, reports), hold, |id| {
            positions.get(id).copied()
        })
    }

    /// `children` in their `order`, with the rows `hold` keeps where it
    /// keeps them; `position` finds a held child among `children` by ID.
    fn arrange(
        children: &'a [chat::Subagent],
        order: &Order,
        hold: Option<&Hold>,
        position: impl Fn(&str) -> Option<usize>,
    ) -> Self {
        let rows = |indices: &[usize]| -> Vec<&'a chat::Subagent> {
            indices.iter().map(|&index| &children[index]).collect()
        };
        let (top, folded) = (rows(&order.top), rows(&order.folded));
        let Some(hold) = hold else {
            return Self { top, folded };
        };
        // Held rows keep their places, whatever has become of them; what
        // arrived since follows them. A held row stays on its side of the
        // fold, so finishing never moves a row from under the pointer.
        let find = |id: &String| position(id).map(|index| &children[index]);
        fn key<'k>(child: &'k &chat::Subagent) -> &'k String {
            &child.id
        }
        let top = hold.top.arrange(
            find,
            top.into_iter()
                .filter(|child| !hold.folded.contains(&child.id)),
            key,
        );
        let above: HashSet<&str> = top.iter().map(|child| child.id.as_str()).collect();
        let folded = hold.folded.arrange(
            find,
            folded
                .into_iter()
                .filter(|child| !hold.top.contains(&child.id)),
            key,
        );
        let folded = folded
            .into_iter()
            .filter(|child| !above.contains(child.id.as_str()))
            .collect();
        Self { top, folded }
    }
}

/// The rows the Agents section listed, on each side of its fold, when the
/// pointer came over them, held until it leaves.
///
/// The section sorts subagents by state, so one that finishes, or a new one
/// that starts, moves the rows after it. Under the pointer that would slide
/// another row beneath a click aimed at the first, so the rows stay where
/// they were until the pointer leaves, and only then settle. A held child
/// that finished keeps its row and shows its new state; one that starts
/// meanwhile takes a row after them and is held there too.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Hold {
    top: crate::interaction::hover_hold::Held<String>,
    folded: crate::interaction::hover_hold::Held<String>,
}

impl Hold {
    fn of(rows: &Rows<'_>) -> Self {
        let ids = |rows: &[&chat::Subagent]| {
            crate::interaction::hover_hold::Held::new(rows.iter().map(|child| child.id.clone()))
        };
        Self {
            top: ids(&rows.top),
            folded: ids(&rows.folded),
        }
    }
}

impl Runtime {
    /// What the conversation itself is doing, in the glyph and words its
    /// status line uses, for the pane's inspector. Its subagents are listed
    /// in the inspector's Agents section, though while they alone are at
    /// work it says so rather than Ready.
    pub(in crate::app) fn inspector_status(&self) -> (Option<Icon>, String) {
        self.own_conversation_status()
    }

    /// While a subagent's transcript is open, the main conversation's own
    /// work, a question for the reader, a usage limit or a failure is marked
    /// on the way back to it, since its transcript is not there to say so.
    /// What its subagents do is in their own rows, so it is not repeated
    /// here. It is the status the inspector gives the conversation, so a
    /// usage limit reads as one rather than as a bare error.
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

    /// The subagents the Agents section lists now, in order, held where the
    /// pointer holds them.
    fn agent_rows(&self) -> Rows<'_> {
        let children = &self.snapshot.subagents;
        let mut memo = self.agents_memo.borrow_mut();
        memo.refresh(self);
        let hold = self.agents_hold.as_ref();
        if hold.is_some() && memo.positions.is_none() {
            memo.positions = Some(
                children
                    .iter()
                    .enumerate()
                    .map(|(index, child)| (child.id.clone(), index))
                    .collect(),
            );
        }
        let positions = memo.positions.as_ref();
        Rows::arrange(children, &memo.order, hold, |id| {
            positions.and_then(|positions| positions.get(id).copied())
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
        let ids = |rows: &[&chat::Subagent]| -> Vec<String> {
            rows.iter().map(|child| child.id.clone()).collect()
        };
        let (top, folded) = (ids(&rows.top), ids(&rows.folded));
        if let Some(hold) = self.agents_hold.as_mut() {
            hold.top.extend(top);
            hold.folded.extend(folded);
        }
    }

    /// Ends the pointer's hold on the Agents section's rows; see [`Hold`].
    pub(in crate::app) fn release_agents_hold(&mut self) {
        self.agents_hold = None;
    }

    /// Whether the inspector has subagents to list.
    pub(in crate::app) fn lists_agents(&self) -> bool {
        !self.snapshot.subagents.is_empty()
    }

    /// The Agents section's count and what it means: how many subagents are
    /// live, in the attention tone while one needs the reader, or, with none
    /// live, how many need the reader. Nothing once all of them are over.
    pub(in crate::app) fn agents_count(&self) -> Option<(usize, bool, String)> {
        let mut memo = self.agents_memo.borrow_mut();
        memo.refresh(self);
        memo.count.clone()
    }

    /// The model `child` runs on, when it is reported and is not the
    /// conversation's own, by the name the model picker gives it.
    fn other_model<'a>(&'a self, child: &'a chat::Subagent) -> Option<&'a str> {
        let model = child.model.as_deref().map(str::trim)?;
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
        Some(
            snapshot
                .models
                .iter()
                .find(|known| names(&known.id))
                .map_or(model, |known| known.label.as_str()),
        )
    }

    /// One subagent's row in the Agents section: its state's glyph, its
    /// name and, where it differs, its model. Pressed, it opens the
    /// subagent's transcript; a live one offers Stop over its end, which
    /// `available` enables.
    fn agent_row<'a>(&'a self, child: &'a chat::Subagent, available: bool) -> Element<'a, Message> {
        let target = self.target;
        let selected = self.selected_subagent.as_deref();
        let label = self.child_label(child, CHILD_LABEL_CHARS);
        let description = self.child_description(child, &label);
        let name = crate::interaction::tooltip(
            Element::from(crate::ui_controls::fade_text(label)),
            description.clone(),
        );
        let label = match self.other_model(child) {
            Some(model) => crate::ui_controls::trailing(
                name,
                crate::ui_controls::FadeText::caption(model.to_owned()),
                space::S,
            ),
            None => name,
        };
        let mut row = crate::ui_controls::list_row(None, "")
            .label(label)
            .icon_element(crate::sidebar::status_glyph(
                child_icon(child, self.session.launch.provider),
                design::ROW_ICON_SIZE,
            ))
            .name(description)
            .id(card_control_id(target.card, &row_control(&child.id)))
            .selected(selected == Some(child.id.as_str()))
            .dense()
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
                    .note("The conversation and its other subagents carry on"),
                )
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
        let row: Element<'a, Message> = row.into();
        if stoppable {
            crate::ui_controls::hover_reveal::region(row, &region)
        } else {
            row
        }
    }

    /// The Agents section's rows, which hold still under the pointer. A
    /// row opens its subagent's transcript in the pane, and a live one
    /// offers Stop over its end while the pointer is on it or it has focus.
    pub(in crate::app) fn agents_view(&self) -> Element<'_, Message> {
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
        let more = |folded: bool, hidden: usize| -> ([u8; 32], Element<'_, Message>) {
            let next = hidden.min(PAGE);
            (
                key(b"more\0", if folded { "finished" } else { "" }),
                crate::ui_controls::list_row(None, format!("Show {next} more"))
                    .icon_element(crate::ui_controls::passive_icon(
                        Icon::ChevronDown,
                        design::COMPACT_ICON_SIZE,
                    ))
                    .name(format!(
                        "Show {next} more {}, of {hidden} not listed",
                        if next == 1 { "subagent" } else { "subagents" },
                    ))
                    .id(card_control_id(target.card, more_control(folded)))
                    .dense()
                    .on_press(action(Action::AgentsMore(target)))
                    .into(),
            )
        };
        let listed = |side: &[&chat::Subagent]| side.len().min(limit);
        let mut children: Vec<_> = Vec::with_capacity(listed(&rows.top) + 2);
        children.extend(
            rows.top[..listed(&rows.top)]
                .iter()
                .map(|child| (key(b"agent\0", &child.id), self.agent_row(child, available))),
        );
        if rows.top.len() > limit {
            children.push(more(false, rows.top.len() - limit));
        }
        if !rows.folded.is_empty() {
            let count = rows.folded.len();
            let shown = self.finished_agents_shown;
            children.push((
                key(b"fold\0", ""),
                crate::ui_controls::list_row(None, format!("{count} finished"))
                    .icon_element(crate::ui_controls::passive_icon(
                        if shown {
                            Icon::ChevronDown
                        } else {
                            Icon::ChevronRight
                        },
                        design::COMPACT_ICON_SIZE,
                    ))
                    .name(format!(
                        "{count} finished {}, {}",
                        if count == 1 { "subagent" } else { "subagents" },
                        if shown { "shown" } else { "hidden" }
                    ))
                    .id(card_control_id(target.card, FINISHED_CONTROL))
                    .dense()
                    .on_press(action(Action::AgentsFinished(target, !shown)))
                    .into(),
            ));
            if shown {
                children.extend(
                    rows.folded[..listed(&rows.folded)].iter().map(|child| {
                        (key(b"agent\0", &child.id), self.agent_row(child, available))
                    }),
                );
                if rows.folded.len() > limit {
                    children.push(more(true, rows.folded.len() - limit));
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

    /// The header over a subagent's transcript, while one is shown: the way
    /// back to the conversation, marked while the conversation itself needs
    /// the reader, then whose transcript it is, by its state's glyph and its
    /// name, and its Stop control while it can be stopped, which
    /// `available` enables.
    pub(super) fn subagent_header(
        &self,
        width: f32,
        available: bool,
    ) -> Option<Element<'_, Message>> {
        let child = self.selected_child()?;
        let target = self.target;
        let label = self.child_label(child, CHILD_LABEL_CHARS);
        let description = self.child_description(child, &label);
        let parent = self.parent_tab_state();
        let mut back = vec![crate::ui_controls::passive_icon(
            Icon::ChevronLeft,
            design::COMPACT_ICON_SIZE,
        )];
        back.push(
            design::caption(if width >= BACK_LABEL_WIDTH {
                "Back to the conversation"
            } else {
                "Back"
            })
            .wrapping(iced::widget::text::Wrapping::None)
            .into(),
        );
        if let Some((glyph, _)) = &parent {
            back.push(crate::sidebar::status_glyph(
                *glyph,
                design::COMPACT_ICON_SIZE,
            ));
        }
        let back = widget::button::custom(
            widget::row::with_children(back)
                .spacing(space::XXS)
                .align_y(Alignment::Center),
        )
        .name(match &parent {
            Some((_, state)) => format!("Back to the conversation: {state}"),
            None => "Back to the conversation".to_owned(),
        })
        .id(card_control_id(target.card, BACK_CONTROL))
        .class(crate::ui_controls::control_style(false, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::SelectSubagent(target, None)));
        let mut tip =
            crate::interaction::RichTip::new("Back to the conversation").shortcut("Escape");
        if let Some((_, state)) = &parent {
            tip = tip.note(format!("The conversation: {state}"));
        }
        let mut row = vec![
            crate::interaction::tooltip(back, tip),
            // Whose transcript it is says the rest to a pointer that rests
            // on it, and to assistive technology as its name.
            crate::interaction::tooltip(
                crate::ui_controls::labelled(
                    widget::row::with_children(vec![
                        crate::sidebar::status_glyph(
                            child_icon(child, self.session.launch.provider),
                            design::COMPACT_ICON_SIZE,
                        ),
                        crate::ui_controls::fade_text(label.clone()).into(),
                    ])
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
                    description.clone(),
                ),
                description,
            ),
        ];
        if self.stoppable(child) {
            row.push(
                crate::ui_controls::icon_button(
                    Icon::Stop,
                    crate::interaction::RichTip::new(format!("Stop {label}"))
                        .note("The conversation and its other subagents carry on"),
                )
                .compact()
                .id(card_control_id(target.card, HEADER_STOP_CONTROL))
                .on_press_maybe(available.then(|| {
                    action(Action::Command(
                        target,
                        Command::StopSubagent {
                            id: child.id.clone(),
                        },
                    ))
                }))
                .into(),
            );
        }
        Some(
            widget::row::with_children(row)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .into(),
        )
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
    /// conversation, as the header's way back does, once nothing drawn over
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

    /// Back in the conversation, the keyboard on the header that went with
    /// the subagent's transcript moves to the composer rather than being
    /// lost with it.
    pub(super) fn leave_subagent_header(card: CardId) -> Task<Message> {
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
