//! Reads what each response used from a provider's own transcript.
//!
//! Only counts leave a transcript: tokens, model, time, directory and
//! conversation. Prompts and replies are never kept.
use crate::agent::Provider;
use crate::chat::Usage;
use crate::chat::pricing::{Context, Response, Speed};
use crate::scan::{self, Reader};
use memchr::memmem;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// A longer record is skipped. A response repeats its usage in the record of
/// each of its parts, so one that is a huge file being written is still
/// counted from the others.
const LONGEST: usize = 16 << 20;
/// Read buffer size. Small enough that stopping early on a held record reads
/// at most 64 KiB instead of 1 MiB, while kernel readahead keeps sequential
/// scans fast.
const CHUNK: usize = 64 << 10;
/// Steps that read at least this much cold history drop their consumed pages
/// from the page cache; smaller incremental reads on active transcripts stay
/// warm.
const UNCACHE: u64 = 1 << 20;
/// The longest pause between the records Codex copies into a new thread from
/// the one it came from. It writes them at once, while a model takes longer
/// than this to answer.
const COPYING_MS: i64 = 1_000;

/// One response, or the later correction of one already counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Used {
    /// Tells this response from every other, however many transcripts copied
    /// it.
    pub id: u64,
    pub at_ms: i64,
    /// The conversation a person or an agent started, for a helper's response
    /// too.
    pub conversation: String,
    pub directory: PathBuf,
    pub model: String,
    pub speed: Speed,
    pub context: Context,
    pub helper: bool,
    pub tokens: Response,
    /// What the provider said it cost, in microdollars.
    pub reported: Option<u64>,
}

/// Where a reading of a transcript stopped and what it has to remember.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub offset: u64,
    /// See [`scan::tail_hash`].
    pub tail: u64,
    /// Whether its end was reached once, so that only what was written since
    /// can be missing.
    pub whole: bool,
    state: State,
}

/// What earlier records of a transcript said that later ones depend on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    conversation: Option<String>,
    /// The conversation that started this one as its helper.
    parent: Option<String>,
    hosted: bool,
    directory: PathBuf,
    model: String,
    speed: Speed,
    /// While the records copied from the thread this one came from are read,
    /// when the latest of them was written.
    copied_ms: Option<i64>,
    /// The latest running total of a provider that reports one.
    total: Option<[u64; 4]>,
    /// The latest response and its output, which the next record often
    /// repeats.
    latest: Option<(u64, u64)>,
}

/// What a step of reading found.
#[derive(Debug, Default)]
pub struct Step {
    pub used: Vec<Used>,
    pub place: Place,
    /// Whether anything is left to read for now.
    pub more: bool,
    /// Timestamp of the first response past `until_ms` that stopped this step,
    /// if any. Callers need not re-read the file until `until_ms` reaches this.
    pub held_at_ms: Option<i64>,
    pub bytes: u64,
}

impl Place {
    /// Whether its transcript says cagents started the conversation.
    pub fn hosted(&self) -> bool {
        self.state.hosted
    }

    /// The conversation ID this transcript belongs to, once read.
    pub fn conversation(&self) -> Option<&str> {
        self.state.conversation.as_deref()
    }

    /// Whether this transcript belongs to a subagent/helper rather than a
    /// top-level conversation.
    pub fn is_helper(&self) -> bool {
        self.state.parent.is_some()
    }
}

/// Reads `path` on from `place`, stopping at the first record past `budget`
/// bytes, or before the first response made after `until_ms`. A transcript that did not only grow since is read from its start,
/// which counts nothing twice: responses are told apart by their IDs. `None`
/// when it could not be read or `cancel` was set.
pub fn step(
    provider: Provider,
    path: &Path,
    place: &Place,
    budget: u64,
    until_ms: Option<i64>,
    cancel: &AtomicBool,
) -> Option<Step> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut place = place.clone();
    let verified_tail = place.offset > 0
        && place.offset <= len
        && scan::tail_hash(&mut file, place.offset) == Some(place.tail);
    if place.offset > len || (place.offset > 0 && !verified_tail) {
        place = Place::default();
    }
    let (start, whole) = (place.offset, place.whole);
    if len.saturating_sub(start) >= UNCACHE {
        scan::read_uncached(&file);
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut records = Records {
        parser: Parser::new(provider, path)?,
        offset: start,
        state: place.state,
        used: Vec::new(),
        until_ms,
        held_at_ms: None,
    };
    let more = scan::read_records(
        &mut file,
        &mut records,
        (start, len),
        (CHUNK, LONGEST),
        cancel,
        |records| records.held_at_ms.is_some() || records.offset - start >= budget,
    )?;
    let Records {
        offset,
        state,
        used,
        held_at_ms,
        ..
    } = records;
    let tail = if offset == start && verified_tail {
        place.tail
    } else {
        scan::tail_hash(&mut file, offset)?
    };
    let advanced = offset.saturating_sub(start);
    if held_at_ms.is_none() && advanced >= UNCACHE {
        // Drop only the cold page-aligned interior already parsed, keeping the
        // tail boundary for the next step's `tail_hash` and any unread bytes
        // warm in page cache.
        const PAGE: u64 = 4096;
        let drop_start = start.next_multiple_of(PAGE);
        let drop_end = offset.saturating_sub(scan::BOUNDARY_BYTES) & !(PAGE - 1);
        if drop_end > drop_start {
            scan::uncache_range(&file, drop_start, drop_end - drop_start);
        }
    }
    let more = more && held_at_ms.is_none() && offset < len;
    Some(Step {
        used,
        place: Place {
            offset,
            tail,
            whole: whole || !more,
            state,
        },
        more,
        held_at_ms,
        bytes: advanced,
    })
}

struct Records {
    parser: Parser,
    offset: u64,
    state: State,
    used: Vec<Used>,
    until_ms: Option<i64>,
    /// Timestamp of the held record that stopped reading, if any.
    held_at_ms: Option<i64>,
}

impl Reader for Records {
    fn record(&mut self, line: &[u8]) {
        let before = self.until_ms.map(|_| self.state.clone());
        let start = self.used.len();
        self.parser.record(&mut self.state, line, &mut self.used);
        if let Some((until_ms, before)) = self.until_ms.zip(before)
            && let Some(held_at_ms) = self.used[start..]
                .iter()
                .filter(|used| used.at_ms > until_ms)
                .map(|used| used.at_ms)
                .min()
        {
            self.used.truncate(start);
            self.state = before;
            self.held_at_ms = Some(held_at_ms);
        }
    }

    fn reached(&mut self, offset: u64) {
        if self.held_at_ms.is_none() {
            self.offset = offset;
        }
    }
}

/// How each provider's transcript is read.
#[expect(
    clippy::large_enum_variant,
    reason = "one is made for each file read, and never moved into a collection"
)]
enum Parser {
    Claude {
        usage: memmem::Finder<'static>,
        /// Whether the file is one of a helper's.
        helper: bool,
    },
    Codex([memmem::Finder<'static>; 4]),
    Omp {
        usage: memmem::Finder<'static>,
        session: memmem::Finder<'static>,
        parent: Option<String>,
    },
    Muse {
        finders: [memmem::Finder<'static>; 6],
        session: Option<String>,
        index: Option<MuseIndexRow>,
    },
}

impl Parser {
    fn new(provider: Provider, path: &Path) -> Option<Self> {
        let finder = |text: &'static str| memmem::Finder::new(text.as_bytes());
        Some(match provider {
            Provider::Claude => Self::Claude {
                usage: finder("\"output_tokens\""),
                helper: path
                    .components()
                    .any(|part| part.as_os_str() == "subagents"),
            },
            Provider::Codex => Self::Codex([
                finder("\"token_count\""),
                finder("\"turn_context\""),
                finder("\"thread_settings_applied\""),
                finder("\"session_meta\""),
            ]),
            Provider::Omp => Self::Omp {
                usage: finder("\"totalTokens\""),
                session: finder("\"session\""),
                parent: omp_parent(path),
            },
            Provider::Muse => {
                let session = super::find::muse_conversation(path).map(str::to_owned);
                let index = session.as_deref().and_then(|id| muse_index_row(path, id));
                Self::Muse {
                    finders: [
                        finder("\"model_completed\""),
                        finder("\"runtime.session.metadata\""),
                        finder("\"session_start_intake"),
                        finder("\"model_request_configured\""),
                        finder("\"provider_request_options_configured\""),
                        finder("\"retained_frame\""),
                    ],
                    session,
                    index,
                }
            }
            // Other ACP providers keep no transcript with figures in it.
            _ => return None,
        })
    }

    fn record(&self, state: &mut State, line: &[u8], out: &mut Vec<Used>) {
        match self {
            Self::Claude { usage, helper } => {
                if usage.find(line).is_some()
                    && let Some(record) = parse(line)
                    && let Some(used) = claude(state, record, *helper)
                {
                    out.push(used);
                }
            }
            Self::Codex(finders) => {
                if finders.iter().any(|finder| finder.find(line).is_some())
                    && let Some(record) = parse(line)
                    && let Some(used) = codex(state, record)
                {
                    out.push(used);
                }
            }
            Self::Omp {
                usage,
                session,
                parent,
            } => {
                // Its first record names the conversation.
                let matched = if state.conversation.is_none() {
                    session.find(line).is_some()
                } else {
                    usage.find(line).is_some()
                };
                if matched
                    && let Some(record) = parse(line)
                    && let Some(used) = omp(state, record, parent.as_deref())
                {
                    out.push(used);
                }
            }
            Self::Muse {
                finders,
                session,
                index,
            } => {
                if !finders.iter().any(|finder| finder.find(line).is_some()) {
                    return;
                }
                let Some(value) = parse::<serde_json::Value>(line) else {
                    return;
                };
                if value["retained_frame"].is_string() {
                    for child in value["children"].as_array().into_iter().flatten() {
                        if let Some(raw) = child["record_json"].as_str()
                            && let Ok(record) = serde_json::from_str::<serde_json::Value>(raw)
                            && let Some(used) =
                                muse(state, &record, session.as_deref(), index.as_ref())
                        {
                            out.push(used);
                        }
                    }
                } else if let Some(used) = muse(state, &value, session.as_deref(), index.as_ref()) {
                    out.push(used);
                }
            }
        }
    }
}

fn parse<T: DeserializeOwned>(line: &[u8]) -> Option<T> {
    serde_json::from_slice(line).ok()
}

fn milliseconds(text: &str) -> Option<i64> {
    text.parse::<jiff::Timestamp>()
        .ok()
        .map(jiff::Timestamp::as_millisecond)
}

/// FNV-1a over `parts`, stable across builds because it is stored.
fn identity(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &byte in part.iter().chain(&[0xff]) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeRecord {
    #[serde(rename = "type")]
    kind: String,
    timestamp: String,
    session_id: String,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    is_sidechain: bool,
    message: ClaudeMessage,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    id: String,
    model: String,
    usage: ClaudeUsage,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation: Option<ClaudeWritten>,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    speed: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeWritten {
    #[serde(default)]
    ephemeral_1h_input_tokens: u64,
}

fn claude(state: &mut State, record: ClaudeRecord, helper: bool) -> Option<Used> {
    if record.kind != "assistant" {
        return None;
    }
    let ClaudeMessage { id, model, usage } = record.message;
    let id = identity(&[b"claude", id.as_bytes()]);
    // Each part of a response repeats it, and only its output can still grow.
    if state
        .latest
        .is_some_and(|(latest, output)| latest == id && usage.output_tokens <= output)
    {
        return None;
    }
    let written = usage.cache_creation_input_tokens.unwrap_or(0);
    let written_long = usage
        .cache_creation
        .map_or(0, |written| written.ephemeral_1h_input_tokens)
        .min(written);
    let tokens = Response {
        input: usage.input_tokens,
        cached: usage.cache_read_input_tokens.unwrap_or(0),
        written: written - written_long,
        written_long,
        output: usage.output_tokens,
    };
    // Claude Code writes its own notices as responses that used nothing.
    if tokens.is_empty() {
        return None;
    }
    let at_ms = milliseconds(&record.timestamp)?;
    if let Some(directory) = record.cwd {
        state.directory = directory;
    }
    state.latest = Some((id, usage.output_tokens));
    Some(Used {
        id,
        at_ms,
        // A helper's records and those a fork copied name the conversation
        // that used them.
        conversation: record.session_id,
        directory: state.directory.clone(),
        model,
        speed: Speed::named(usage.speed.as_deref()),
        context: Context::of(tokens.prompt()),
        helper: helper || record.is_sidechain,
        tokens,
        reported: None,
    })
}

/// What the turn that the message `prompt` began used, by the Claude
/// transcript `path`, which must end with that turn. The counts are those
/// Claude reports of a whole turn: every response's, without its helpers' and
/// without what the cache served. `None` where nothing answered the message.
pub fn claude_turn(path: &Path, prompt: &str, cancel: &AtomicBool) -> Option<Usage> {
    struct Turn<'a> {
        prompt: &'a str,
        finder: memmem::Finder<'a>,
        parser: Parser,
        began: bool,
        state: State,
        /// The latest count of each response, in order.
        used: Vec<(u64, Response)>,
    }
    impl Reader for Turn<'_> {
        fn record(&mut self, line: &[u8]) {
            if !self.began {
                #[derive(Deserialize)]
                struct Message {
                    #[serde(rename = "type")]
                    kind: String,
                    uuid: String,
                }
                self.began = self.finder.find(line).is_some()
                    && parse::<Message>(line).is_some_and(|message| {
                        message.kind == "user" && message.uuid == self.prompt
                    });
                return;
            }
            let mut found = Vec::new();
            self.parser.record(&mut self.state, line, &mut found);
            for used in found {
                if used.helper {
                    continue;
                }
                match self.used.iter_mut().rfind(|(id, _)| *id == used.id) {
                    Some((_, tokens)) => *tokens = used.tokens,
                    None => self.used.push((used.id, used.tokens)),
                }
            }
        }

        fn reached(&mut self, _offset: u64) {}
    }
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut turn = Turn {
        prompt,
        finder: memmem::Finder::new(prompt),
        parser: Parser::new(Provider::Claude, path)?,
        began: false,
        state: State::default(),
        used: Vec::new(),
    };
    scan::read_records(
        &mut file,
        &mut turn,
        (0, len),
        (CHUNK, LONGEST),
        cancel,
        |_| false,
    )?;
    let (_, last) = turn.used.last()?;
    Some(Usage {
        input_tokens: turn.used.iter().map(|(_, tokens)| tokens.input).sum(),
        output_tokens: turn.used.iter().map(|(_, tokens)| tokens.output).sum(),
        context_tokens: last.prompt(),
        ..Usage::default()
    })
}

#[derive(Deserialize)]
struct CodexRecord {
    timestamp: String,
    #[serde(rename = "type")]
    kind: String,
    payload: CodexPayload,
}

/// The fields of the four kinds of record read, each absent from the others.
#[derive(Deserialize)]
struct CodexPayload {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    forked_from_id: Option<String>,
    #[serde(default)]
    originator: Option<String>,
    #[serde(default)]
    source: Option<serde_json::Value>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    thread_settings: Option<CodexSettings>,
    #[serde(default)]
    info: Option<CodexInfo>,
}

#[derive(Deserialize)]
struct CodexSettings {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    service_tier: Option<String>,
    #[serde(default)]
    cwd: Option<PathBuf>,
}

#[derive(Deserialize)]
struct CodexInfo {
    total_token_usage: CodexTokens,
    last_token_usage: CodexTokens,
}

/// Cached and written input are parts of the input, and reasoning of the
/// output.
#[derive(Deserialize)]
struct CodexTokens {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cached_input_tokens: u64,
    #[serde(default)]
    cache_write_input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

impl CodexTokens {
    fn counts(&self) -> [u64; 4] {
        [
            self.input_tokens,
            self.cached_input_tokens,
            self.cache_write_input_tokens,
            self.output_tokens,
        ]
    }
}

fn codex(state: &mut State, record: CodexRecord) -> Option<Used> {
    let CodexRecord {
        timestamp,
        kind,
        payload,
    } = record;
    if let Some(before) = state.copied_ms {
        let at_ms = milliseconds(&timestamp)?;
        state.copied_ms = (at_ms - before <= COPYING_MS).then_some(at_ms);
    }
    match (kind.as_str(), payload.kind.as_deref()) {
        // A fork repeats the record of the thread it came from after its own.
        ("session_meta", _) if state.conversation.is_none() => {
            state.conversation = payload.id;
            state.directory = payload.cwd.unwrap_or_default();
            state.hosted = payload
                .originator
                .is_some_and(|originator| originator.starts_with("cagents"));
            let helper = payload
                .source
                .as_ref()
                .is_some_and(|source| source.get("subagent").is_some());
            // Some versions start a helper with a copy and don't say so.
            if helper || payload.forked_from_id.is_some() {
                state.copied_ms = milliseconds(&timestamp);
            }
            // `session_id` names the thread a person started, however many
            // helpers are between it and this one.
            state.parent = payload.source.filter(|_| helper).and_then(|source| {
                payload
                    .session_id
                    .filter(|session| Some(session) != state.conversation.as_ref())
                    .or_else(|| {
                        source["subagent"]["thread_spawn"]["parent_thread_id"]
                            .as_str()
                            .map(str::to_owned)
                    })
            });
            None
        }
        ("turn_context", _) => {
            if let Some(model) = payload.model {
                state.model = model;
            }
            if let Some(directory) = payload.cwd {
                state.directory = directory;
            }
            None
        }
        ("event_msg", Some("thread_settings_applied")) => {
            let settings = payload.thread_settings?;
            state.speed = Speed::named(settings.service_tier.as_deref());
            if let Some(model) = settings.model {
                state.model = model;
            }
            if let Some(directory) = settings.cwd {
                state.directory = directory;
            }
            None
        }
        ("event_msg", Some("token_count")) => {
            let conversation = state.conversation.clone()?;
            let info = payload.info?;
            let (total, last) = (
                info.total_token_usage.counts(),
                info.last_token_usage.counts(),
            );
            let grown = state.total.map(|previous| {
                let mut grown = [0; 4];
                for (grown, (now, before)) in grown.iter_mut().zip(total.iter().zip(previous)) {
                    *grown = now.checked_sub(before)?;
                }
                Some(grown)
            });
            state.total = Some(total);
            // Counted in the thread it was copied from, whose time it lost.
            if state.copied_ms.is_some() {
                return None;
            }
            let [input, cached, written, output] = match grown {
                // It repeats its latest figures, as when a request fails.
                Some(Some([0, _, _, 0])) => return None,
                Some(Some(grown)) => grown,
                // The first figures of a resumed thread include what earlier
                // transcripts counted, and a total that fell started over.
                Some(None) | None => last,
            };
            let tokens = Response {
                input: input.saturating_sub(cached.saturating_add(written)),
                cached,
                written,
                written_long: 0,
                output,
            };
            if tokens.is_empty() {
                return None;
            }
            Some(Used {
                id: identity(&[
                    b"codex",
                    conversation.as_bytes(),
                    &total[0].to_le_bytes(),
                    &total[3].to_le_bytes(),
                ]),
                at_ms: milliseconds(&timestamp)?,
                conversation: state.parent.clone().unwrap_or(conversation),
                directory: state.directory.clone(),
                model: state.model.clone(),
                speed: state.speed,
                context: Context::of(last[0]),
                helper: state.parent.is_some(),
                tokens,
                reported: None,
            })
        }
        _ => None,
    }
}

#[derive(Deserialize)]
struct OmpRecord {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    id: Option<String>,
    timestamp: String,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    message: Option<OmpMessage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OmpMessage {
    role: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    response_id: Option<String>,
    #[serde(default)]
    usage: Option<OmpUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OmpUsage {
    #[serde(default)]
    input: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    cache_read: u64,
    #[serde(default)]
    cache_write: u64,
    #[serde(default)]
    cost: Option<OmpCost>,
}

#[derive(Deserialize)]
struct OmpCost {
    #[serde(default)]
    total: f64,
}

/// A helper's transcript is in a folder named for its conversation's,
/// `<time>_<conversation>/<helper>.jsonl`, and that of a helper's own helper
/// in a folder within it.
fn omp_parent(path: &Path) -> Option<String> {
    path.ancestors().skip(1).find_map(|folder| {
        let (_, id) = folder.file_name()?.to_str()?.rsplit_once('_')?;
        uuid::Uuid::try_parse(id).ok().map(|_| id.to_owned())
    })
}

fn omp(state: &mut State, record: OmpRecord, parent: Option<&str>) -> Option<Used> {
    if record.kind == "session" && state.conversation.is_none() {
        state.conversation = record.id;
        state.directory = record.cwd.unwrap_or_default();
        state.parent = parent.map(str::to_owned);
        return None;
    }
    let message = record
        .message
        .filter(|message| message.role == "assistant")?;
    let conversation = state.conversation.clone()?;
    let usage = message.usage?;
    let tokens = Response {
        input: usage.input,
        cached: usage.cache_read,
        written: usage.cache_write,
        written_long: 0,
        output: usage.output,
    };
    if tokens.is_empty() {
        return None;
    }
    let response = message.response_id.or(record.id)?;
    Some(Used {
        id: identity(&[b"omp", response.as_bytes()]),
        at_ms: milliseconds(&record.timestamp)?,
        conversation: state.parent.clone().unwrap_or(conversation),
        directory: state.directory.clone(),
        model: message.model.unwrap_or_default(),
        speed: Speed::Standard,
        context: Context::of(tokens.prompt()),
        helper: state.parent.is_some(),
        tokens,
        // Omp says zero where it has no price.
        reported: usage
            .cost
            .map(|cost| (cost.total * 1_000_000.0).round() as u64)
            .filter(|microusd| *microusd > 0),
    })
}

/// Optional metadata from Muse's `session-index.db` used only as a fallback
/// when a session log omits `model_id` or `workspace_root`.
#[derive(Debug, Clone, Default)]
struct MuseIndexRow {
    directory: Option<PathBuf>,
    model: Option<String>,
    parent: Option<String>,
}

/// Reads optional fallback metadata for `session_id` from Muse's sibling
/// `session-index.db` (`<muse_root>/session-index.db`), read-only without
/// following symlinks. Silently returns `None` when absent, locked, or corrupt.
fn muse_index_row(log_path: &Path, session_id: &str) -> Option<MuseIndexRow> {
    // `<muse_root>/sessions/YYYY/MM/DD/<uuid>/session.jsonl` -> 6th ancestor is `<muse_root>`.
    let muse_root = log_path
        .ancestors()
        .find(|dir| dir.file_name().and_then(|name| name.to_str()) == Some("sessions"))?
        .parent()?;
    let index_path = muse_root.join("session-index.db");
    if !std::fs::symlink_metadata(&index_path).is_ok_and(|meta| meta.file_type().is_file()) {
        return None;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
        | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW
        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let db = rusqlite::Connection::open_with_flags(&index_path, flags).ok()?;
    let _ = db.busy_timeout(std::time::Duration::from_millis(50));
    let row = db
        .query_row(
            "SELECT workspace_root, model_id, msp_parent_session_id FROM sessions WHERE session_id = ?1 LIMIT 1",
            [session_id],
            |row| {
                let workspace: Option<String> = row.get(0)?;
                let model: Option<String> = row.get(1)?;
                let parent: Option<String> = row.get(2)?;
                Ok((workspace, model, parent))
            },
        )
        .ok()?;
    Some(MuseIndexRow {
        directory: row.0.map(PathBuf::from).filter(|path| path.is_absolute()),
        model: row.1.filter(|model| !model.trim().is_empty()),
        parent: row.2.filter(|parent| !parent.trim().is_empty()),
    })
}

fn muse(
    state: &mut State,
    record: &serde_json::Value,
    expected_session: Option<&str>,
    index: Option<&MuseIndexRow>,
) -> Option<Used> {
    if record["record_type"] != "event" || record["stream"]["kind"] != "session" {
        return None;
    }
    let stream_id = record["stream"]["id"].as_str()?;
    if stream_id.is_empty() {
        return None;
    }
    if let Some(expected) = expected_session
        && !stream_id.eq_ignore_ascii_case(expected)
    {
        return None;
    }
    if state.conversation.is_none() {
        state.conversation = Some(stream_id.to_owned());
        if let Some(index) = index {
            if state.directory.as_os_str().is_empty()
                && let Some(dir) = &index.directory
            {
                state.directory.clone_from(dir);
            }
            if state.model.is_empty()
                && let Some(model) = &index.model
            {
                state.model.clone_from(model);
            }
            if state.parent.is_none() {
                state.parent.clone_from(&index.parent);
            }
        }
    }
    let payload = &record["payload"];
    match record["payload_type"].as_str()? {
        "runtime.session.metadata" if payload["kind"] == "metadata" => {
            let meta = &payload["record"];
            if let Some(dir) = meta["workspace_root"]
                .as_str()
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
            {
                state.directory = dir;
            }
            if let Some(model) = meta["model_id"]
                .as_str()
                .map(str::trim)
                .filter(|model| !model.is_empty())
            {
                state.model = model.to_owned();
            }
            if state.parent.is_none()
                && let Some(parent) = meta["parent_session_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|parent| !parent.is_empty())
            {
                state.parent = Some(parent.to_owned());
            }
            None
        }
        "runtime.session"
            if payload["kind"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("session_start_intake")) =>
        {
            let meta = &payload["payload"]["session_metadata"];
            if let Some(dir) = meta["workspace_root"]
                .as_str()
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
            {
                state.directory = dir;
            }
            if let Some(model) = meta["model_id"]
                .as_str()
                .map(str::trim)
                .filter(|model| !model.is_empty())
            {
                state.model = model.to_owned();
            }
            None
        }
        "runtime.session" if payload["kind"] == "run" => {
            let event = &payload["event"];
            if let Some(model) = event["model"]
                .as_str()
                .or_else(|| event["model_id"].as_str())
                .map(str::trim)
                .filter(|model| !model.is_empty())
            {
                state.model = model.to_owned();
            }
            if event["kind"] != "model_completed" {
                return None;
            }
            let usage = &event["usage"];
            if !usage.is_object() {
                return None;
            }
            let input_tokens = usage["input_tokens"].as_u64().unwrap_or(0);
            let output_tokens = usage["output_tokens"].as_u64().unwrap_or(0);
            let cached_tokens = usage["cached_tokens"]
                .as_u64()
                .or_else(|| usage["cache_read_tokens"].as_u64())
                .unwrap_or(0);
            let cache_write_tokens = usage["cache_write_tokens"].as_u64().unwrap_or(0);
            // Muse reports cached/written tokens as subsets of `input_tokens`
            // and `reasoning_tokens` as a subset of `output_tokens`.
            let tokens = Response {
                input: input_tokens
                    .saturating_sub(cached_tokens.saturating_add(cache_write_tokens)),
                cached: cached_tokens,
                written: cache_write_tokens,
                written_long: 0,
                output: output_tokens,
            };
            if tokens.is_empty() {
                return None;
            }
            let recorded_at_us = record["recorded_at"].as_i64()?;
            if recorded_at_us <= 0 {
                return None;
            }
            let at_ms = recorded_at_us / 1_000;
            let conversation = state.conversation.clone()?;
            let event_key = record["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .or_else(|| {
                    payload["source_run_record_id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                })
                .map(str::to_owned)
                .or_else(|| {
                    record["sequence"]
                        .as_u64()
                        .map(|sequence| format!("seq:{sequence}"))
                })?;
            Some(Used {
                id: identity(&[b"muse", conversation.as_bytes(), event_key.as_bytes()]),
                at_ms,
                conversation: state.parent.clone().unwrap_or(conversation),
                directory: state.directory.clone(),
                model: state.model.clone(),
                speed: Speed::Standard,
                context: Context::of(tokens.prompt()),
                helper: state.parent.is_some(),
                tokens,
                reported: None,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
