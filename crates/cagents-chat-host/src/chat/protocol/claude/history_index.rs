use super::*;

/// A subagent's sidecar metadata, which is small and never a link.
pub(super) fn sidecar_meta(path: &Path) -> Option<Value> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() <= 16 * 1024)
    {
        return None;
    }
    // At once: serde_json reads an unbuffered file one byte per read(2).
    let mut metadata = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, 16 * 1024), &mut metadata).ok()?;
    serde_json::from_slice(&metadata).ok()
}

/// Whether an agent's ID can be part of a file's name. One made for an agent
/// with a name has that name in it, as `acritic-oracle-ea02dd179a17ceeb`.
pub(super) fn names_a_sidecar(agent: &str) -> bool {
    !agent.is_empty()
        && agent
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// What the indexed end of a transcript has whole.
pub(super) struct Ending {
    /// The tool calls made in it.
    pub(super) calls: HashSet<String>,
    /// Its first message from Claude, which can have begun before it: each
    /// block has a record of its own.
    pub(super) first_message: Option<String>,
    /// Where the transcript ended when it was read. What Claude had still been
    /// writing then comes after it.
    pub(super) end: u64,
    /// About how many links come before it, at the rate of those in it.
    pub(super) links_before: usize,
    /// Whether the rest is read once a page needs it, rather than the page
    /// refused.
    pub(super) goes_on: bool,
}

// Port of the official SDK's _build_conversation_chain, with a bounded offset
// index rather than retaining the full transcript. Never scan other sessions.
pub(super) struct History {
    pub(super) file: File,
    /// An incomplete final write can still finish on this open descriptor.
    pub(super) tail: Option<PendingTail>,
    /// One completed tail can still arrive live after ordinary carriers age out.
    pub(super) recovered_tail: Option<(String, usize)>,
    pub(super) chain: Vec<Link>,
    pub(super) offset: usize,
    pub(super) session_id: String,
    pub(super) subagent_dir: Option<PathBuf>,
    /// Calls the permission check blocked, as cagents saved them.
    pub(super) blocked_calls: HashSet<ScopedId>,
    /// Set when a reader asked for only the end of a transcript and something
    /// precedes it.
    pub(super) ending: Option<Ending>,
    /// Each Agent tool call, with the order it was made in.
    pub(super) agent_tools: HashMap<String, usize>,
    /// Provider IDs for historical call occurrences that needed a scope.
    pub(super) agent_raw_tools: HashMap<String, String>,
    /// The agent ID Claude Code gave each background agent, which names its
    /// sidecar files.
    pub(super) agent_ids: HashMap<String, String>,
    /// The agent ID Claude Code gave each agent, in the foreground or the
    /// background, which a later `SendMessage` or `TaskStop` addresses it by.
    pub(super) agent_addresses: HashMap<String, String>,
    /// What each Agent call named its agent and its task. Every launch in
    /// the history is listed on resume, and a sidecar out of reach, or one
    /// that records only the agent's type, must not leave it nameless.
    pub(super) agent_labels: HashMap<String, AgentLabel>,
    pub(super) agent_status: HashMap<String, ToolStatus>,
    /// The Agent calls that failed, or were stopped, with nothing in the
    /// transcript from their agent.
    pub(super) failed_launches: HashMap<String, FailedLaunch>,
    /// Latest actual user prompt on the displayed chain; provider notices and
    /// tool-result carriers never advance the current failure scope.
    pub(super) latest_prompt: Option<u64>,
    /// Where the displayed branch's last turn starts, whoever or whatever
    /// started it ([`opens_turn`]).
    pub(super) latest_turn: Option<u64>,
    pub(super) opening_title: Option<crate::chat::OpeningTitle>,
    /// Active-branch `(call_offset, block_index)` sites for top-level plan tool
    /// calls (`TodoWrite`, `TaskCreate`, `TaskUpdate`, `TaskList`), consumed
    /// once at startup to seed tasks created before the newest history page.
    pub(super) plan_call_sites: HashSet<(u64, usize)>,
    /// Active-branch record offsets carrying a `tool_result` correlated via
    /// `result_calls` to a `plan_call_sites` entry, consumed once at startup.
    pub(super) plan_result_records: HashSet<u64>,
    pub(super) background_agent_tools: HashSet<String>,
    /// How the background work other calls started ended, by call, as the
    /// transcript's notifications recorded it. One entry per notified call,
    /// each with a bounded summary, so that any page replayed later can tell
    /// a launch that was settled from one that never was.
    pub(super) call_outcomes: HashMap<String, TaskOutcome>,
    /// Result carriers' ancestor calls across the visible branches. Offset
    /// metadata only; no input or patch bodies are retained.
    pub(super) result_calls: history_branches::ResultCalls,
    /// The reader's messages that steered a turn the agent was at work on.
    pub(super) steers: HashSet<u64>,
    pub(super) stop_markers: HashMap<u64, Vec<String>>,
    /// What the records whose stop was not the person's say instead.
    pub(super) stop_notices: HashMap<u64, &'static str>,
    pub(super) stopped_tools: HashMap<u64, HashMap<usize, u64>>,
    pub(super) unavailable_results: HashMap<u64, HashSet<usize>>,
    pub(super) tool_identities: history_branches::ToolIdentities,
    /// Messages in this conversation that were skipped because they were
    /// damaged, such as cut short by a crash.
    pub(super) damaged: usize,
    /// Messages in this conversation too large to show, such as a huge tool
    /// output.
    pub(super) oversized: usize,
    /// Whether each skipped message is marked where it was. One whose
    /// parent could not be read has no known place.
    pub(super) marked: bool,
    /// How many links and items the pages handed over so far held.
    pub(super) handed: (usize, usize),
}
/// One step of the conversation, oldest first once indexed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Link {
    /// A record's offset, length and first content block.
    Record(u64, u64, usize),
    /// Where messages that could not be shown were.
    Gap(Gap),
}
/// Messages skipped at one place in a conversation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Gap {
    /// Where the first of them was written, which names the gap.
    pub(super) at: u64,
    pub(super) damaged: usize,
    pub(super) oversized: usize,
    /// The conversation goes further back than what was indexed.
    pub(super) earlier: bool,
}
impl Link {
    pub(super) fn offset(&self) -> Option<u64> {
        match self {
            Self::Record(offset, ..) => Some(*offset),
            Self::Gap(_) => None,
        }
    }
}
impl Gap {
    pub(super) fn add(&mut self, skipped: &Skipped) {
        if skipped.oversized {
            self.oversized += 1;
        } else {
            self.damaged += 1;
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.damaged + self.oversized == 0 && !self.earlier
    }
}

pub(super) struct PendingTail {
    pub(super) at: u64,
    pub(super) end: u64,
    pub(super) after: Option<String>,
    /// The logical message ID and its next block at the saved boundary.
    pub(super) message: Option<(String, usize)>,
    pub(super) visible: bool,
    pub(super) shown: bool,
    pub(super) retry_at: Option<Instant>,
    pub(super) retry_delay: Duration,
}

impl PendingTail {
    pub(super) fn retry_with_backoff(&mut self) {
        self.retry_at = Some(Instant::now() + self.retry_delay);
        self.retry_delay = (self.retry_delay * 2).min(TRANSCRIPT_RETRY_MAX);
    }

    pub(super) fn item(&self) -> Item {
        gap_item(Gap {
            at: self.at,
            damaged: 1,
            ..Gap::default()
        })
    }
}
/// A record that could not be read, with what its start still says. Claude
/// Code writes a record's parent, branch and kind before its content, so a
/// record cut short, or one too large to read, usually still names them.
#[derive(Debug, Default)]
pub(super) struct Skipped {
    /// Where the record started.
    pub(super) at: usize,
    pub(super) uuid: Option<String>,
    pub(super) message_id: Option<String>,
    /// The record's parent, `Some(None)` when it recorded none.
    pub(super) parent: Option<Option<String>>,
    pub(super) logical_parent: Option<String>,
    /// The record's `type`, or its message's role when its type, written
    /// after the message, was lost.
    pub(super) kind: Option<String>,
    pub(super) subtype: Option<String>,
    pub(super) sidechain: bool,
    pub(super) team: bool,
    pub(super) oversized: bool,
    pub(super) oversized_tool_result: Option<String>,
}
impl Skipped {
    /// Whether the record could have been a message shown in this
    /// conversation: a cut progress or system record, or a subagent's or
    /// teammate's message, loses nothing the reader would have seen.
    pub(super) fn shown(&self) -> bool {
        !self.sidechain
            && !self.team
            && self
                .kind
                .as_deref()
                .is_none_or(|kind| matches!(kind, "user" | "assistant"))
    }
    /// Whether the record began a compacted conversation, which leads back
    /// to the turns it summarised rather than to a parent.
    pub(super) fn compaction(&self) -> bool {
        self.parent == Some(None)
            && (self.subtype.as_deref() == Some("compact_boundary")
                || self.logical_parent.is_some())
    }
}

pub(super) fn old_unterminated_tail(file: &File, end: u64, read_started: SystemTime) -> bool {
    // A recent write or a size change may leave a record incomplete in this
    // read. Report damage once the observed end is old and still present.
    let Ok(current) = file.metadata() else {
        return false;
    };
    current.len() == end
        && current
            .modified()
            .ok()
            .and_then(|modified| read_started.duration_since(modified).ok())
            .is_some_and(|age| age >= TRANSCRIPT_WRITE_GRACE)
}

/// Reads what the start of a record that could not be read still says.
pub(super) fn skipped_record(bytes: &[u8], at: usize, oversized: bool) -> Skipped {
    struct Record<'a>(&'a mut Skipped);
    impl<'de> serde::de::DeserializeSeed<'de> for Record<'_> {
        type Value = ();
        fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            deserializer.deserialize_map(self)
        }
    }
    impl<'de> serde::de::Visitor<'de> for Record<'_> {
        type Value = ();
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a transcript record")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            use serde::de::IgnoredAny;
            let record = self.0;
            // Each field is kept as soon as it is read, so whatever came
            // before the point the record was cut at survives the error.
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                match &*key {
                    "parentUuid" => record.parent = Some(map.next_value()?),
                    "logicalParentUuid" => record.logical_parent = map.next_value()?,
                    "uuid" => record.uuid = map.next_value()?,
                    "type" => record.kind = map.next_value()?,
                    "subtype" => record.subtype = map.next_value()?,
                    "isSidechain" => {
                        record.sidechain = map.next_value::<Option<bool>>()? == Some(true);
                    }
                    "teamName" => {
                        record.team = map
                            .next_value::<Option<String>>()?
                            .is_some_and(|team| !team.is_empty());
                    }
                    "message" => map.next_value_seed(Message(record))?,
                    // An attachment's or progress record's body comes before
                    // its type, and only those records have one, so a record
                    // cut inside it is known not to be a message.
                    "attachment" => {
                        record.kind.get_or_insert_with(|| "attachment".into());
                        map.next_value::<IgnoredAny>()?;
                    }
                    "data" => {
                        record.kind.get_or_insert_with(|| "progress".into());
                        map.next_value::<IgnoredAny>()?;
                    }
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(())
        }
    }
    struct Message<'a>(&'a mut Skipped);
    impl<'de> serde::de::DeserializeSeed<'de> for Message<'_> {
        type Value = ();
        fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            deserializer.deserialize_any(self)
        }
    }
    impl<'de> serde::de::Visitor<'de> for Message<'_> {
        type Value = ();
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a message")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                match key.as_ref() {
                    "role" => {
                        let role = map.next_value::<Option<String>>()?;
                        // The record's own type, when it came first, decides.
                        if self.0.kind.is_none() {
                            self.0.kind = role;
                        }
                    }
                    "id" => {
                        let id = map.next_value::<Option<std::borrow::Cow<'de, str>>>()?;
                        self.0.message_id =
                            id.filter(|id| id.len() <= 1024).map(|id| id.into_owned());
                    }
                    _ => {
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
            }
            Ok(())
        }
        fn visit_unit<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(())
        }
    }
    let mut skipped = Skipped {
        at,
        oversized,
        ..Skipped::default()
    };
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let _ = serde::de::DeserializeSeed::deserialize(Record(&mut skipped), &mut deserializer);
    skipped
}
/// The skipped record that was a message's parent: the one with the parent's
/// UUID, or else, as Claude Code writes a record just after its parent, the
/// latest one written before the message, unless a main conversation message
/// came between them. A subagent's or teammate's record is never a main
/// conversation message's parent.
pub(super) fn skipped_parent(
    skipped: &[Skipped],
    crossed: &[bool],
    written: &[(usize, &str)],
    parent: &str,
    before: usize,
) -> Option<usize> {
    let open = |index: &usize| {
        let record = &skipped[*index];
        !crossed[*index] && !record.sidechain && !record.team
    };
    if let Some(index) = (0..skipped.len())
        .filter(open)
        .find(|index| skipped[*index].uuid.as_deref() == Some(parent))
    {
        return Some(index);
    }
    let message = written[..written.partition_point(|(order, _)| *order < before)]
        .last()
        .map(|(order, _)| *order);
    (0..skipped.len())
        .rev()
        .filter(open)
        .find(|index| skipped[*index].at < before && skipped[*index].uuid.is_none())
        .filter(|index| message.is_none_or(|message| message < skipped[*index].at))
}
/// Why a conversation's saved history cannot be shown.
#[derive(Debug)]
pub(super) enum HistoryUnavailable {
    /// There is no transcript, so Claude Code has nothing to resume either.
    Missing(String),
    /// The lookup could not confirm a source. Do not start a provider based on
    /// an inaccessible or invalid location.
    Unconfirmed(super::super::SetupError),
    /// The transcript is there, but cagents cannot read it, for example
    /// because it is damaged. Claude Code may still resume from
    /// it.
    Unreadable(super::super::SetupError),
}
pub(super) type HistoryCalls = HashMap<usize, std::sync::Arc<Value>>;
#[derive(Debug)]
pub(super) struct HistoryRecord {
    pub(super) frame: Value,
    /// The reader's message here steered a turn the agent was at work on.
    pub(super) steered: bool,
    pub(super) stop_markers: Vec<String>,
    /// What the stop shown here says, where it was not the person's.
    pub(super) stop_notice: Option<&'static str>,
    pub(super) stopped_tools: HashSet<usize>,
    pub(super) unavailable_results: HashSet<usize>,
    pub(super) tool_calls: HistoryCalls,
    /// Messages that could not be shown at this point, in place of a record.
    pub(super) gap: Option<Gap>,
}
impl std::ops::Deref for HistoryRecord {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.frame
    }
}
pub(super) struct HistoryNode {
    pub(super) parent: Option<String>,
    /// Whether the record belongs to the main conversation rather than to a
    /// subagent or teammate.
    pub(super) main: bool,
    /// The parent this record was first written with, when a rewrite moved
    /// it. On resume Claude Code rewrites the messages a compaction kept
    /// with the summary as their parent; only this still leads to the turns
    /// before them.
    // Outer None means no parent rewrite; Some(None) preserves a root.
    pub(super) first_parent: Option<Option<String>>,
    /// Where this record was first written; a rewrite moves `order`.
    pub(super) first_order: usize,
    /// Where a compaction boundary leads back to. Compaction starts a new
    /// parent chain, so only this leads to the turns it summarised.
    pub(super) compaction: Option<Compaction>,
    /// The record's part in a manual compaction, when it has one.
    pub(super) compact_record: Option<CompactRecord>,
    pub(super) visible: bool,
    /// What the agent said or did.
    pub(super) assistant: bool,
    /// The reader's message Claude Code took into a running turn, as against
    /// one cagents delivered there.
    pub(super) queued_reader: bool,
    pub(super) message: bool,
    pub(super) task_notice: bool,
    pub(super) top_level: bool,
    pub(super) turn_boundary: bool,
    /// Where the record begins or ends a turn, whether the reader's own
    /// message began the work that follows. A compaction's summary does
    /// neither: the turn it was made in goes on.
    pub(super) asks: Option<bool>,
    pub(super) tool_result_carrier: bool,
    pub(super) range: (u64, u64, usize),
    /// Where the first record of the same provider message is. Claude Code
    /// writes each block of one in a record of its own, and a block written
    /// after an earlier one's result need not lead back to all of them.
    pub(super) message_start: u64,
    pub(super) order: usize,
    pub(super) tool_refs: Vec<(String, usize, bool)>,
    pub(super) agents: Vec<history_branches::AgentCall>,
    pub(super) result: history_branches::ResultDetails,
}
impl HistoryNode {
    pub(super) fn original_parent(&self) -> Option<&str> {
        self.first_parent
            .as_ref()
            .unwrap_or(&self.parent)
            .as_deref()
    }
}
/// Claude Code records a manual compaction's summary before the `/compact`
/// the user typed; the live stream shows the command first.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CompactRecord {
    Summary,
    Command,
}
pub(super) struct Compaction {
    /// The record Claude Code names as the boundary's predecessor.
    pub(super) logical_parent: Option<String>,
    /// The main conversation's newest message before the boundary. Claude
    /// Code sometimes names a logical parent recorded after its boundary,
    /// within the new chain, or one it never kept; the summarised turns
    /// continue from here then.
    pub(super) preceding: Option<String>,
}
/// Which of the reader's messages in `chain` steered a turn, placed as
/// [`TurnWork`](crate::chat::turn_work::TurnWork) places them live. Claude
/// Code writes the prompt that begins a turn as a `user` record and one it
/// takes into a running turn as an attachment, so only an attachment, after
/// something the agent said or did in a turn the reader began, is a steer.
///
/// `branch` holds every record that leads to the newest: a turn can begin
/// with one that is never shown, which `chain` leaves out.
pub(super) fn index_steers(
    nodes: &HashMap<String, HistoryNode>,
    branch: &HashSet<&str>,
    chain: &[Link],
) -> HashSet<u64> {
    let mut steers = HashSet::new();
    if !nodes
        .values()
        .any(|node| node.visible && node.queued_reader)
    {
        return steers;
    }
    let by_offset: HashMap<u64, &HistoryNode> = nodes
        .values()
        .filter(|node| node.visible && node.top_level)
        .map(|node| (node.range.0, node))
        .collect();
    let mut unshown: Vec<(u64, bool)> = branch
        .iter()
        .filter_map(|id| nodes.get(*id))
        .filter(|node| !node.visible)
        .filter_map(|node| Some((node.range.0, node.asks?)))
        .collect();
    unshown.sort_unstable();
    let mut unshown = unshown.into_iter().peekable();
    let (mut asked, mut worked) = (false, false);
    for offset in chain.iter().filter_map(Link::offset) {
        while let Some((_, asks)) = unshown.next_if(|(at, _)| *at < offset) {
            (asked, worked) = (asks, false);
        }
        let Some(node) = by_offset.get(&offset) else {
            continue;
        };
        if let Some(asks) = node.asks {
            (asked, worked) = (asks, false);
        } else if node.assistant {
            worked = true;
        } else if node.queued_reader {
            if asked && worked {
                steers.insert(offset);
            } else {
                (asked, worked) = (true, false);
            }
        }
    }
    steers
}
/// Attach each receipt to its last surviving carrier on the displayed
/// history. A native stop record in that turn is authoritative.
pub(super) fn index_stop_markers(
    stops: Vec<StopReceipt>,
    nodes: &HashMap<String, HistoryNode>,
    chain: &[Link],
    provider_stops: &HashMap<u64, String>,
    refused_results: &HashSet<u64>,
) -> HashMap<u64, Vec<String>> {
    let mut markers = HashMap::<u64, Vec<String>>::new();
    for stop in stops {
        if let Some(node) = stop
            .anchors
            .iter()
            .filter_map(|id| nodes.get(id))
            .find(|node| node.visible)
        {
            markers.entry(node.range.0).or_default().push(stop.id);
        }
    }
    if !markers.is_empty() {
        // Walk the saved ancestry so a stop on a later automatic
        // turn or a sibling branch cannot absorb an earlier receipt.
        let mut crossed = HashSet::new();
        for id in chain
            .iter()
            .filter_map(Link::offset)
            .filter_map(|at| provider_stops.get(&at))
        {
            let mut parent = nodes.get(id).and_then(HistoryNode::original_parent);
            while let Some((id, node)) = parent.and_then(|id| nodes.get(id).map(|node| (id, node)))
            {
                markers.remove(&node.range.0);
                if !refused_results.contains(&node.range.0) || !crossed.insert(id) {
                    break;
                }
                parent = node.original_parent();
            }
        }
        for ids in markers.values_mut() {
            ids.sort_unstable();
        }
    }
    markers
}

/// What the transcript alone says of an Agent call that failed without a
/// sign of its agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FailedLaunch {
    /// In words Claude Code refuses to start an agent with.
    Refused,
    /// In words that don't tell.
    Unclear,
    /// By a stop, whose words are the same whether the call still waited to
    /// be allowed or its agent was at work.
    Stopped,
}

/// How much a conversation's sidecar files say of which agents ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AgentFiles {
    /// Each can be read, and every agent whose ID the transcript gave has
    /// one, so an agent without one never ran.
    Whole,
    /// Some are missing or out of reach.
    Partial,
    /// None was ever made, and the transcript gave no agent's ID.
    Never,
}

/// Project a stop onto the calls of its saved turn. Walking the original
/// ancestry keeps sibling resumes out of the stop, and indexing exact blocks
/// lets a call, its result and the marker be read on different pages.
///
/// Of calls made together that ancestry holds only some, and fewer of their
/// results, as each result leads back to its own call. The rest are found by
/// the message the calls share and by the call each result answers.
pub(super) fn index_stopped_tools(
    nodes: &HashMap<String, HistoryNode>,
    markers: &HashMap<u64, Vec<String>>,
    provider_stops: &HashMap<u64, String>,
    result_calls: &history_branches::ResultCalls,
) -> HashMap<u64, HashMap<usize, u64>> {
    let mut stopped = HashMap::<u64, HashMap<usize, u64>>::new();
    if markers.is_empty() && provider_stops.is_empty() {
        return stopped;
    }
    let parent = |node: &HistoryNode| node.original_parent().and_then(|id| nodes.get(id));
    let conversation_message = |node: &HistoryNode| node.message && !node.task_notice;
    let mut children = HashMap::new();
    if !markers.is_empty() {
        // A progress or task record can point to a message without being
        // part of a reply. Index only paths that lead to another message.
        for (id, node) in nodes
            .iter()
            .filter(|(_, node)| node.top_level && conversation_message(node))
        {
            let mut child = (id.as_str(), node);
            while let Some(parent_id) = child.1.original_parent() {
                match children.entry(parent_id) {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        entry.insert(None);
                        break;
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(Some(child));
                    }
                }
                let Some(parent) = nodes.get(parent_id).filter(|parent| {
                    parent.top_level
                        && !conversation_message(parent)
                        && parent.first_order < child.1.first_order
                }) else {
                    break;
                };
                child = (parent_id, parent);
            }
        }
    }
    let mut messages = HashMap::<u64, Vec<&HistoryNode>>::new();
    // Each answered call, with the place of its result if that is a refusal.
    let mut refusals = HashMap::<(u64, usize), Option<(u64, usize)>>::new();
    for node in nodes.values() {
        let offset = node.range.0;
        let shown = node.visible && node.top_level;
        if shown && node.assistant && !node.tool_refs.is_empty() {
            messages.entry(node.message_start).or_default().push(node);
        }
        for &(block, (call, _, _, call_block)) in result_calls.get(&offset).into_iter().flatten() {
            if block != SKILL_INSTRUCTIONS {
                let refusal = (shown && node.result.denied(block)).then_some((offset, block));
                refusals
                    .entry((call, call_block))
                    .and_modify(|known| *known = (*known).min(refusal))
                    .or_insert(refusal);
            }
        }
    }
    for (id, anchor) in nodes
        .iter()
        .filter(|(_, node)| node.visible && node.top_level)
    {
        let mut cursor = if provider_stops.contains_key(&anchor.range.0) {
            parent(anchor)
        } else if markers.contains_key(&anchor.range.0) {
            // The carrier UUID seen live need not survive in the transcript.
            // Follow only consecutive results on an unbranched continuation.
            let mut id = id.as_str();
            let mut tail = anchor;
            let mut order = anchor.first_order;
            while let Some(Some((next_id, next))) = children.get(id)
                && (!conversation_message(next) || next.tool_result_carrier)
                && !next.turn_boundary
                && next.first_order > order
            {
                id = next_id;
                order = next.first_order;
                if next.tool_result_carrier {
                    tail = next;
                }
            }
            Some(tail)
        } else {
            continue;
        };
        let stop_offset = cursor.map_or(anchor.range.0, |tail| tail.range.0.max(anchor.range.0));
        let mut stop_tool = |offset, block| {
            stopped
                .entry(offset)
                .or_default()
                .entry(block)
                .and_modify(|latest| *latest = (*latest).max(stop_offset))
                .or_insert(stop_offset);
        };
        let answer = |call: &(u64, usize), last_said: u64| {
            refusals
                .get(call)
                .map(|refusal| refusal.filter(|(at, _)| (last_said..stop_offset).contains(at)))
        };
        let mut results = HashMap::new();
        let mut refusal_suffix = true;
        // The newest record before the stop that isn't a result: a refusal
        // written before it was the person's own.
        let mut last_said = 0;
        let mut walked = HashSet::new();
        let mut walked_messages = HashSet::new();
        while let Some(node) = cursor.filter(|node| node.main && !node.turn_boundary) {
            if node.range.0 != anchor.range.0 && markers.contains_key(&node.range.0) {
                break;
            }
            if node.top_level {
                let offset = node.range.0;
                walked.insert(offset);
                let calls = result_calls.get(&offset).map_or(&[][..], Vec::as_slice);
                for &(block, (call, _, _, call_block)) in calls {
                    if block != SKILL_INSTRUCTIONS {
                        results.entry((call, call_block)).or_insert(
                            (refusal_suffix && node.result.denied(block))
                                .then_some((offset, block)),
                        );
                    }
                }
                if refusal_suffix && node.visible {
                    for block in node.result.denials() {
                        if calls
                            .binary_search_by_key(&block, |(known, _)| *known)
                            .is_err()
                        {
                            stop_tool(offset, block);
                        }
                    }
                }
                if node.visible {
                    if node.assistant {
                        walked_messages.insert(node.message_start);
                    }
                    for (_, block, result) in &node.tool_refs {
                        if !*result {
                            let call = (offset, *block);
                            let met = results.get(&call).copied();
                            match met.or_else(|| answer(&call, last_said)) {
                                None if !history_branches::AgentCall::is_background(
                                    &node.agents,
                                    *block,
                                ) =>
                                {
                                    stop_tool(offset, *block);
                                }
                                Some(Some((result, result_block))) => {
                                    stop_tool(offset, *block);
                                    stop_tool(result, result_block);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if refusal_suffix
                    && node.visible
                    && conversation_message(node)
                    && !node.tool_result_carrier
                {
                    refusal_suffix = false;
                    last_said = offset;
                }
            }
            cursor = parent(node);
        }
        for node in walked_messages
            .iter()
            .filter_map(|message| messages.get(message))
            .flatten()
        {
            let offset = node.range.0;
            if walked.contains(&offset) || offset > stop_offset {
                continue;
            }
            for (_, block, _) in node.tool_refs.iter().filter(|(_, _, result)| !result) {
                match answer(&(offset, *block), last_said) {
                    None if !history_branches::AgentCall::is_background(&node.agents, *block) => {
                        stop_tool(offset, *block);
                    }
                    Some(Some((result, result_block))) => {
                        stop_tool(offset, *block);
                        stop_tool(result, result_block);
                    }
                    _ => {}
                }
            }
        }
    }
    stopped
}

impl Claude {
    pub(super) fn history_for_session(&self) -> Option<&History> {
        self.history.as_ref().filter(|history| {
            self.session_id
                .as_ref()
                .is_none_or(|id| id == &history.session_id)
        })
    }

    pub(super) fn pending_tail_base(&self, message: &str) -> Option<usize> {
        let (saved, base) = self
            .history_for_session()?
            .tail
            .as_ref()?
            .message
            .as_ref()?;
        (saved == message).then_some(*base)
    }

    pub(super) fn recovered_tail_base(&self, carrier: &str) -> Option<usize> {
        let (saved, base) = self.history_for_session()?.recovered_tail.as_ref()?;
        (saved == carrier).then_some(*base)
    }

    pub(super) fn refresh_history_tail(&mut self) -> Step {
        let mut step = Step::default();
        let Some(history) = self.history.as_mut().filter(|history| {
            !self.activity.is_busy()
                && self
                    .session_id
                    .as_ref()
                    .is_none_or(|id| id == &history.session_id)
        }) else {
            return step;
        };
        let Some(tail) = history.tail.as_ref() else {
            return step;
        };
        let mut append = super::super::HistoryAppend {
            after: tail
                .shown
                .then(|| tail.item().id)
                .or_else(|| tail.after.clone()),
            items: Vec::new(),
            settles_tools: false,
            relocate: Vec::new(),
        };
        match history.refresh_tail(self.saved_root.as_deref(), &mut step, &mut append) {
            Ok(Some(record)) => {
                let carrier = string(&record.frame, "uuid").to_owned();
                let base = record["_cagents_block_base"]
                    .as_u64()
                    .map(|base| base as usize);
                let completed = if let Some(ids) = self.carrier_items.get(&carrier) {
                    // Live supplied the row bodies. The saved record now
                    // tells us where they belong, even if a new turn began
                    // before that carrier reached stdout.
                    if !self.carrier_parent.contains_key(&carrier) {
                        append.relocate.clone_from(ids);
                    }
                    self.carrier_offsets.get(&carrier).copied().or(base)
                } else {
                    let settles_tools =
                        record["message"]["content"]
                            .as_array()
                            .is_some_and(|blocks| {
                                blocks
                                    .iter()
                                    .any(|block| string(block, "type") == "tool_result")
                            });
                    match self.replay_history_page(&[record]) {
                        Ok(replay) => {
                            append.settles_tools = settles_tools;
                            for event in replay.events {
                                match event {
                                    Event::Item(item) => append.items.push(item),
                                    event => step.events.push(event),
                                }
                            }
                            base
                        }
                        Err(error) => {
                            tracing::warn!(%error, "Cannot replay a completed Claude transcript record");
                            None
                        }
                    }
                };
                if let Some(base) = completed
                    && let Some(history) = &mut self.history
                {
                    history.recovered_tail = Some((carrier, base));
                }
            }
            Err(error) => {
                if matches!(error, super::super::SetupError::Unavailable(_)) {
                    if let Some(tail) = history.tail.as_mut() {
                        tail.retry_with_backoff();
                    }
                } else {
                    history.tail = None;
                }
                tracing::warn!(%error, "Cannot reread a Claude transcript tail");
            }
            Ok(None) => {}
        }
        if !append.items.is_empty() || !append.relocate.is_empty() {
            self.stop_earlier_steps(&mut append.items);
            step.history_append = Some(append);
        }
        step
    }

    pub(super) fn elicitation(&mut self, raw: Value) -> Result<Step, String> {
        let id = required(&raw, "request_id")?.to_owned();
        let request = &raw["request"];
        let mut step = Step::default();
        let fields = match string(request, "mode") {
            "url" => {
                let url = required(request, "url")?;
                let parsed = url::Url::parse(url)
                    .map_err(|_| "Claude elicitation supplied an invalid URL")?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err("Claude elicitation URL must use HTTP(S)".into());
                }
                step.events.push(Event::OpenUrl {
                    url: url.into(),
                    instructions: string(request, "message").into(),
                });
                Ok(vec![])
            }
            "form" | "" => super::super::elicitation::form(
                &request["requested_schema"],
                super::super::elicitation::Dialect::Mcp,
            )
            .map(|(_, fields)| fields)
            .map_err(|reason| format!("cagents can't show this Claude MCP form: {reason}")),
            mode => Err(format!("Unsupported Claude elicitation mode {mode}")),
        };
        let (fields, actions) = match fields {
            Ok(fields) => (
                fields,
                vec![
                    choice("accept", "Submit"),
                    choice("decline", "Decline"),
                    choice("cancel", "Cancel"),
                ],
            ),
            Err(message) => {
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
                (
                    vec![],
                    vec![choice("decline", "Decline"), choice("cancel", "Cancel")],
                )
            }
        };
        step.events.push(Event::Request(Request {
            kind: chat::RequestKind::Consent,
            id: id.clone(),
            title: format!("Claude MCP: {}", string(request, "mcp_server_name")),
            description: string(request, "message").into(),
            fields,
            actions,
            subject: None,
        }));
        self.pending.insert(id, raw);
        Ok(step)
    }
    pub(super) fn answer_elicitation(
        &mut self,
        id: String,
        action: String,
        answers: Vec<Answer>,
    ) -> Result<Step, String> {
        let request = &self
            .pending
            .get(&id)
            .ok_or("Claude elicitation is no longer pending")?["request"];
        let response = match action.as_str() {
            "decline" | "cancel" => json!({"action":action}),
            "accept" => {
                if string(request, "mode") == "url" {
                    if !answers.is_empty() {
                        return Err("Claude URL elicitation does not accept form fields".into());
                    }
                    json!({"action":"accept"})
                } else {
                    let (form, _) = super::super::elicitation::form(
                        &request["requested_schema"],
                        super::super::elicitation::Dialect::Mcp,
                    )?;
                    let content = form.content(&answers)?;
                    json!({"action":"accept", "content":content})
                }
            }
            _ => return Err("Claude elicitation expects accept, decline, or cancel".into()),
        };
        if encoded_len(&response)? >= MAX_PAYLOAD {
            return Err("Claude elicitation response must be smaller than 30 MiB".into());
        }
        let mut step = Step {
            writes: vec![
                json!({"type":"control_response", "response":{"subtype":"success", "request_id":id, "response":response}}),
            ],
            ..Step::default()
        };
        self.retire(id, &mut step);
        Ok(step)
    }
}
