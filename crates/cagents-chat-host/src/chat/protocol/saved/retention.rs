//! Keep a conversation's supplemental facts together. A collection pass
//! lets confirmed provider transcripts keep their facts until storage pressure.
//! Missing sessions are eligible after a day, and inconclusive or unrecorded
//! sessions after 90 days. Reopening renews that window. The budget counts
//! both allocated and apparent file size, and collection skips hosted chats.
use super::{
    ACCESSED, BLOCKED_CALLS, CLAUDE_STOP_CAUSES, CODEX_STOP_CAUSES, Metadata, QUESTIONS, Root,
    SOURCE, STOP_MARKERS, STOPPED_COMMANDS, Source, data_root, fs_safety, io_error, is_session_id,
    legacy_temp_name, lock, lock_name, locks, private_file, publish, publish_accessed, read_bytes,
    read_source, require_owned, root, same_inode, system_relative,
};
use crate::{
    agent::claude::TranscriptPresence,
    chat::protocol::{HostedTranscriptSessions, TranscriptPrune},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, SystemTime},
};

const MAX_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);
const ORPHAN_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
const CLOCK_JUMP: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const LAST_PASS: &str = "last-transcript-pass";
const EVICTION_BATCH: usize = 32;
const BUDGET: Usage = Usage {
    bytes: 128 * 1024 * 1024,
    entries: 16_384,
};

#[derive(Serialize, Deserialize)]
struct PassTime {
    wall: SystemTime,
    boot: Option<(crate::model::BootId, Duration)>,
}

#[derive(Serialize, Deserialize)]
struct ClockAnchor {
    /// The last pass whose clock was trusted. Older daemons read only this.
    #[serde(flatten)]
    trusted: PassTime,
    /// A pass that rejected a large clock change. Later passes measure from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rebased: Option<PassTime>,
    /// Records age no earlier than the most recent rejected clock change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    age_floor: Option<SystemTime>,
}

impl ClockAnchor {
    fn baseline(&self) -> &PassTime {
        self.rebased.as_ref().unwrap_or(&self.trusted)
    }
}

impl PassTime {
    fn current() -> Self {
        let wall = SystemTime::now();
        let boot = crate::model::current_boot_id()
            .ok()
            .zip(crate::process::clock::since_boot().ok());
        Self { wall, boot }
    }

    fn inferred_boot_wall(&self) -> Option<SystemTime> {
        self.wall.checked_sub(self.boot.as_ref()?.1)
    }

    fn age_evidence(&self, anchor: Option<&ClockAnchor>) -> AgeEvidence {
        use AgeEvidence::{Trusted, Untrusted};
        let Some(anchor) = anchor else {
            return Trusted;
        };
        let previous = anchor.baseline();
        let Ok(wall) = self.wall.duration_since(previous.wall) else {
            return Untrusted;
        };
        if wall <= CLOCK_JUMP {
            return Trusted;
        }
        let Some(((boot, now), (previous_boot, then))) =
            self.boot.as_ref().zip(previous.boot.as_ref())
        else {
            return Untrusted;
        };
        // Elapsed time on the same boot can corroborate a long interval,
        // including suspension, independently of filesystem timestamps.
        if boot == previous_boot {
            return if now
                .checked_sub(*then)
                .is_some_and(|elapsed| wall.saturating_sub(elapsed) <= CLOCK_JUMP)
            {
                Trusted
            } else {
                Untrusted
            };
        }
        if wall.saturating_sub(*now) <= CLOCK_JUMP {
            return Trusted;
        }
        // A file written in a rebased clock's frame cannot confirm the
        // gap from it, so rebase again instead.
        if anchor.rebased.is_some() {
            return Untrusted;
        }
        match self
            .inferred_boot_wall()
            .and_then(|boot_wall| boot_wall.duration_since(SystemTime::UNIX_EPOCH).ok())
        {
            Some(boot_wall) => AgeEvidence::NeedsPreBootWrite { boot_wall },
            None => Untrusted,
        }
    }

    /// Whether the clock moved further than a skipped pass can wait out.
    fn moved_far_from(&self, baseline: &Self) -> bool {
        match self.wall.duration_since(baseline.wall) {
            Ok(forward) => forward > CLOCK_JUMP,
            Err(backward) => backward.duration() > CLOCK_JUMP,
        }
    }
}

enum AgeEvidence {
    Trusted,
    NeedsPreBootWrite { boot_wall: Duration },
    Untrusted,
}

impl AgeEvidence {
    fn observe(&mut self, file: &Metadata, modified: SystemTime) {
        // A write after a jump on this boot cannot corroborate the jump.
        // Check ctime too so a newly published file with a backdated mtime
        // (including our own access marker) cannot supply that evidence.
        if let Self::NeedsPreBootWrite { boot_wall } = *self
            && let Ok(modified) = modified.duration_since(SystemTime::UNIX_EPOCH)
            && modified < boot_wall
            && boot_wall - modified <= CLOCK_JUMP
            && u64::try_from(file.ctime()).is_ok_and(|seconds| {
                (seconds, file.ctime_nsec())
                    < (boot_wall.as_secs(), i64::from(boot_wall.subsec_nanos()))
            })
        {
            *self = Self::Trusted;
        }
    }
}

pub(in crate::chat::protocol) fn collect<G>(
    hosted: impl Fn() -> Option<(HostedTranscriptSessions, G)>,
) -> io::Result<TranscriptPrune> {
    let Some(path) = root() else {
        return Ok(TranscriptPrune::Complete);
    };
    let claude = std::env::home_dir().map(|home| home.join(".claude"));
    prune(
        &path,
        PassTime::current(),
        BUDGET,
        claude.as_deref(),
        hosted,
    )
}

impl HostedTranscriptSessions {
    fn contains(&self, conversation: &Conversation) -> bool {
        match conversation.provider {
            Provider::Claude => self.claude.contains(&conversation.name),
            Provider::Codex => self.codex.contains(&conversation.name),
            Provider::Antigravity => conversation.scopes.iter().any(|scope| match &scope.source {
                Some(Source::Antigravity { session, .. }) => self.antigravity.contains(session),
                _ => {
                    self.antigravity_scope_unknown
                        || self.antigravity_legacy_scopes.contains(&conversation.name)
                }
            }),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Usage {
    bytes: u64,
    entries: u64,
}

impl Usage {
    fn entry(metadata: &Metadata) -> Self {
        Self {
            bytes: metadata.len().max(metadata.blocks().saturating_mul(512)),
            entries: 1,
        }
    }

    fn add_entry(&mut self, metadata: &Metadata) {
        self.add(Self::entry(metadata));
    }

    fn add(&mut self, other: Self) {
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.entries = self.entries.saturating_add(other.entries);
    }

    fn subtract(&mut self, other: Self) {
        self.bytes = self.bytes.saturating_sub(other.bytes);
        self.entries = self.entries.saturating_sub(other.entries);
    }

    fn exceeds(self, budget: Self) -> bool {
        self.bytes > budget.bytes || self.entries > budget.entries
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum Provider {
    Claude,
    Antigravity,
    Codex,
}

impl Provider {
    fn valid_scope(self, scope: &str) -> bool {
        match self {
            Self::Claude | Self::Codex => is_session_id(scope),
            Self::Antigravity => {
                scope.len() == 64 && scope.bytes().all(|byte| byte.is_ascii_hexdigit())
            }
        }
    }

    fn source_presence(self, system: &Root, name: &str, source: &Source) -> TranscriptPresence {
        use TranscriptPresence::{Missing, Present, Unknown};

        let home = match (self, source) {
            (Self::Claude, Source::Claude { config, .. }) => config,
            (Self::Antigravity, Source::Antigravity { home, .. }) => home,
            (Self::Codex, Source::Codex { home }) => home,
            _ => return Unknown,
        };
        let Ok(home) = system_relative(home) else {
            return Unknown;
        };
        let Ok(home) = fs_safety::open_directory_beneath(system, &home) else {
            return Unknown;
        };
        match source {
            Source::Claude {
                cwd, inode, device, ..
            } => {
                let presence = crate::agent::claude::transcript_presence(&home, cwd, name);
                // An unmounted directory can leave another inode at the same
                // path. Its files can establish presence, but not absence.
                if presence == Missing && !same_provider_root(&home, *inode, *device) {
                    Unknown
                } else {
                    presence
                }
            }
            Source::Antigravity {
                inode,
                device,
                session,
                ..
            } => {
                let Ok(metadata) = home.metadata() else {
                    return Unknown;
                };
                if metadata.ino() != *inode {
                    return Unknown;
                }
                let path = Path::new("conversations").join(format!("{session}.db"));
                match fs_safety::metadata_beneath(&home, &path) {
                    Ok(metadata) if metadata.is_file() => Present,
                    Err(error) if error.is_not_found() && *device == Some(metadata.dev()) => {
                        Missing
                    }
                    _ => Unknown,
                }
            }
            // A thread can move to another account's home, or be compressed,
            // so one that isn't found may not be gone.
            Source::Codex { home } => {
                if crate::agent::codex_rollout(home, name)
                    .or_else(|_| crate::agent::codex_archived_rollout(home, name))
                    .is_ok()
                {
                    Present
                } else {
                    Unknown
                }
            }
        }
    }
}

fn same_provider_root(home: &Root, inode: Option<u64>, device: Option<u64>) -> bool {
    home.metadata()
        .is_ok_and(|metadata| Some((metadata.ino(), metadata.dev())) == inode.zip(device))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Evidence {
    Missing,
    NoSource,
    Unknown,
    Present,
}

struct Candidate {
    kind: &'static str,
    metadata: Metadata,
    source: Option<Source>,
    legacy: bool,
    stale_temps: Vec<(OsString, Metadata)>,
}

struct Conversation {
    provider: Provider,
    name: String,
    scopes: Vec<Candidate>,
    latest: SystemTime,
    usage: Usage,
    has_facts: bool,
}

#[derive(Default)]
struct Eviction {
    removed: Usage,
    deferred: bool,
}

struct EvictionScope<'a> {
    kind: Root,
    scope: Root,
    inventory: &'a Metadata,
    facts: Vec<(OsString, Usage)>,
    markers: Vec<(OsString, Usage)>,
}

#[derive(Default)]
struct Evictions {
    conversations: u64,
    usage: Usage,
}

impl Evictions {
    fn add(&mut self, removed: Usage) {
        self.conversations += 1;
        self.usage.add(removed);
    }
}

impl Conversation {
    fn legacy(&self) -> bool {
        self.scopes.iter().any(|scope| scope.legacy)
    }

    fn evidence(&self, system: &Root, default_present: bool) -> Evidence {
        if default_present {
            return Evidence::Present;
        }
        let mut evidence = Evidence::NoSource;
        for source in self.scopes.iter().filter_map(|scope| scope.source.as_ref()) {
            match self.provider.source_presence(system, &self.name, source) {
                TranscriptPresence::Present => return Evidence::Present,
                TranscriptPresence::Unknown => evidence = Evidence::Unknown,
                TranscriptPresence::Missing if evidence == Evidence::NoSource => {
                    evidence = Evidence::Missing;
                }
                TranscriptPresence::Missing => {}
            }
        }
        evidence
    }

    /// How long the conversation has gone unused, counting no earlier than `floor`.
    fn age(&self, now: SystemTime, floor: Option<SystemTime>) -> Duration {
        now.duration_since(floor.map_or(self.latest, |floor| self.latest.max(floor)))
            .unwrap_or_default()
    }

    fn expired(&self, evidence: Evidence, now: SystemTime, floor: Option<SystemTime>) -> bool {
        let age = self.age(now, floor);
        match evidence {
            _ if !self.has_facts => age >= ORPHAN_GRACE,
            Evidence::Missing => age >= ORPHAN_GRACE,
            Evidence::NoSource | Evidence::Unknown => age >= MAX_AGE,
            Evidence::Present => false,
        }
    }

    fn maintain(
        &mut self,
        root: &Root,
        locks: &Root,
        stamp: SystemTime,
        allow_age: bool,
    ) -> io::Result<()> {
        if !self
            .scopes
            .iter()
            .any(|scope| scope.legacy || (allow_age && !scope.stale_temps.is_empty()))
        {
            return Ok(());
        }
        let Some(_guard) = try_lock(locks, &lock_name(&self.name))? else {
            return Ok(());
        };
        for candidate in &mut self.scopes {
            if !candidate.legacy && (!allow_age || candidate.stale_temps.is_empty()) {
                continue;
            }
            let (_, scope) = open_scope(root, candidate.kind, &self.name)?;
            if !unchanged(&candidate.metadata, &scope.metadata()?) {
                continue;
            }
            if candidate.legacy {
                publish_accessed(&scope, stamp)?;
                if let Some(stamped) = private_metadata(&scope, OsStr::new(ACCESSED)) {
                    self.usage.add_entry(&stamped);
                }
                // Keep the legacy flag for this pass, even under quota
                // pressure. Reading the new marker on the next pass clears it.
            }
            if allow_age {
                for (name, file) in &candidate.stale_temps {
                    if private_metadata(&scope, name).is_some_and(|named| unchanged(file, &named))
                        && fs_safety::unlink_within(&scope, name).is_ok()
                    {
                        self.usage.subtract(Usage::entry(file));
                    }
                }
            }
            let metadata = scope.metadata()?;
            self.usage.subtract(Usage::entry(&candidate.metadata));
            self.usage.add_entry(&metadata);
            candidate.metadata = metadata;
        }
        Ok(())
    }

    fn evict<G>(
        &self,
        root: &Root,
        locks: &Root,
        now: SystemTime,
        hosted: impl Fn() -> Option<(bool, G)>,
    ) -> io::Result<Eviction> {
        let name = lock_name(&self.name);
        let Some(_guard) = try_lock(locks, &name)? else {
            return Ok(Eviction {
                deferred: true,
                ..Eviction::default()
            });
        };
        // A writer can publish another of the provider's kinds after
        // inventory. The session lock covers even a kind whose directory did
        // not exist yet.
        if KINDS.into_iter().any(|(kind, provider)| {
            provider == self.provider
                && self.scopes.iter().all(|scope| scope.kind != kind)
                && open_scope(root, kind, &self.name).is_ok()
        }) {
            return Ok(Eviction::default());
        }
        let mut scopes = Vec::new();
        for candidate in &self.scopes {
            let (kind, scope) = match open_scope(root, candidate.kind, &self.name) {
                Ok(opened) => opened,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Eviction::default());
                }
                Err(error) => return Err(error),
            };
            if !unchanged(&candidate.metadata, &scope.metadata()?) {
                return Ok(Eviction::default());
            }
            scopes.push((kind, scope, &candidate.metadata));
        }
        let mut ready = Vec::new();
        for (kind, scope, inventory) in scopes {
            let mut facts = Vec::new();
            let mut markers = Vec::new();
            let legacy_writer = fs_safety::any_entry_within(&scope, |name| {
                if managed_file(name)
                    && let Some(file) = private_metadata(&scope, name)
                {
                    // Older retained actors can still be publishing without
                    // the session lock. Leave their recent temp files alone.
                    if legacy_temp_name(name) && !old_temp(&file, now) {
                        return true;
                    }
                    if name == SOURCE || name == ACCESSED {
                        markers.push((name.to_owned(), Usage::entry(&file)));
                    } else {
                        facts.push((name.to_owned(), Usage::entry(&file)));
                    }
                }
                false
            })
            .map_err(io_error)?;
            if legacy_writer {
                return Ok(Eviction::default());
            }
            ready.push(EvictionScope {
                kind,
                scope,
                inventory,
                facts,
                markers,
            });
        }

        // Keep source and access markers in every scope until all facts in
        // the conversation have gone. A failed batch can then leave facts in
        // either Claude scope without losing their age or source evidence.
        let facts = ready
            .iter()
            .flat_map(|scope| scope.facts.iter().map(|entry| (&scope.scope, entry)));
        let markers = ready
            .iter()
            .flat_map(|scope| scope.markers.iter().map(|entry| (&scope.scope, entry)));
        let mut files = facts.chain(markers).peekable();
        let mut eviction = Eviction::default();
        while files.peek().is_some() {
            // The session lock spans the whole eviction. The host lock only
            // fences registration during one batch, so a reopen that registers
            // between batches keeps every remaining fact.
            let Some((is_hosted, roster_guard)) = hosted() else {
                eviction.deferred = true;
                return Ok(eviction);
            };
            if is_hosted {
                return Ok(eviction);
            }
            let result =
                files
                    .by_ref()
                    .take(EVICTION_BATCH)
                    .try_for_each(|(scope, (name, usage))| {
                        fs_safety::unlink_within(scope, name).map_err(io_error)?;
                        eviction.removed.add(*usage);
                        Ok::<_, io::Error>(())
                    });
            drop(roster_guard);
            if let Err(error) = result {
                if eviction.removed.entries == 0 {
                    return Err(error);
                }
                tracing::warn!(entries = eviction.removed.entries, bytes = eviction.removed.bytes, %error, "Saved transcript eviction was partial");
                return Ok(eviction);
            }
        }
        for EvictionScope {
            kind,
            scope,
            inventory,
            ..
        } in ready
        {
            let cleanup = (|| {
                // Remove the empty directory only if it is still the one
                // named by its parent. Unknown children remain in place.
                let name = Path::new(&self.name);
                let held = scope.metadata()?;
                if fs_safety::metadata_beneath(&kind, name)
                    .is_ok_and(|named| same_inode(&named, &held))
                    && !fs_safety::any_entry_within(&scope, |_| true).map_err(io_error)?
                {
                    fs_safety::remove_directory_within(&kind, name.as_os_str())
                        .map_err(io_error)?;
                    eviction.removed.add_entry(inventory);
                }
                Ok::<_, io::Error>(())
            })();
            if let Err(error) = cleanup {
                tracing::debug!(%error, "Could not remove an empty saved transcript scope");
            }
        }
        Ok(eviction)
    }
}

fn unchanged(before: &Metadata, after: &Metadata) -> bool {
    same_inode(before, after)
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
}

fn try_lock(directory: &Root, name: &str) -> io::Result<Option<crate::instance::OwnedLock>> {
    match lock(directory, OsStr::new(name), libc::LOCK_EX | libc::LOCK_NB) {
        Ok(guard) => Ok(Some(guard)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

fn open_kind(root: &Root, name: &'static str) -> io::Result<Root> {
    let kind = fs_safety::open_directory_beneath(root, Path::new(name)).map_err(io_error)?;
    require_storage_child(root, &kind)?;
    Ok(kind)
}

fn open_scope(root: &Root, kind: &'static str, name: &str) -> io::Result<(Root, Root)> {
    let kind = open_kind(root, kind)?;
    let scope = fs_safety::open_directory_beneath(&kind, Path::new(name)).map_err(io_error)?;
    require_storage_child(&kind, &scope)?;
    Ok((kind, scope))
}

fn require_storage_child(parent: &Root, child: &Root) -> io::Result<()> {
    require_owned(child)?;
    if parent.metadata()?.dev() != child.metadata()?.dev() {
        return Err(io::Error::other(
            "Transcript directory crosses a filesystem boundary",
        ));
    }
    Ok(())
}

fn fact_name(name: &OsStr) -> bool {
    name.as_encoded_bytes()
        .strip_suffix(b".json")
        .is_some_and(|digest| digest.len() == 64 && digest.iter().all(u8::is_ascii_hexdigit))
}

fn temp_name(name: &OsStr) -> bool {
    name.as_encoded_bytes()
        .strip_prefix(b".cagents-tmp-")
        .is_some_and(|suffix| suffix.len() == 32 && suffix.iter().all(u8::is_ascii_hexdigit))
        || legacy_temp_name(name)
}

fn old_temp(metadata: &Metadata, now: SystemTime) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|time| now.duration_since(time).ok())
        .is_some_and(|age| age >= ORPHAN_GRACE)
}

fn managed_file(name: &OsStr) -> bool {
    matches!(name.to_str(), Some(SOURCE | ACCESSED)) || fact_name(name) || temp_name(name)
}

fn private_metadata(scope: &Root, name: &OsStr) -> Option<Metadata> {
    fs_safety::metadata_beneath(scope, Path::new(name))
        .ok()
        .filter(private_file)
}

fn inventory(
    scope: &Root,
    kind: &'static str,
    conversation: &mut Conversation,
    now: SystemTime,
    age_evidence: &mut AgeEvidence,
) -> io::Result<()> {
    let metadata = scope.metadata()?;
    let mut usage = Usage::default();
    let mut stale_temps = Vec::new();
    let mut latest = None;
    let mut has_facts = false;
    let mut was_accessed = false;
    fs_safety::any_entry_within(scope, |name| {
        if !managed_file(name) {
            return false;
        }
        if let Some(file) = private_metadata(scope, name) {
            usage.add_entry(&file);
            let is_fact = fact_name(name);
            has_facts |= is_fact;
            was_accessed |= name == ACCESSED;
            if (is_fact || name == SOURCE || name == ACCESSED)
                && let Ok(modified) = file.modified()
            {
                age_evidence.observe(&file, modified);
                let modified = modified.min(now);
                latest = Some(latest.unwrap_or(modified).max(modified));
            }
            if temp_name(name) && old_temp(&file, now) {
                stale_temps.push((name.to_owned(), file));
            }
        }
        false
    })
    .map_err(io_error)?;

    let source = read_source(scope);
    let latest = latest.unwrap_or(metadata.modified()?.min(now));
    usage.add_entry(&metadata);
    conversation.latest = conversation.latest.max(latest);
    conversation.usage.add(usage);
    conversation.has_facts |= has_facts;
    conversation.scopes.push(Candidate {
        kind,
        metadata,
        legacy: has_facts && !was_accessed && source.is_none(),
        source,
        stale_temps,
    });
    Ok(())
}

fn last_pass(locks: &Root) -> io::Result<Option<ClockAnchor>> {
    match read_bytes(locks, OsStr::new(LAST_PASS), 512) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn save_clock_anchor(locks: &Root, anchor: &ClockAnchor) -> io::Result<()> {
    publish(
        locks,
        OsStr::new(LAST_PASS),
        &serde_json::to_vec(anchor)?,
        true,
    )
    .map(drop)
}

/// A legacy UUID has no working directory key. Check the default provider
/// projects once for all such conversations, and only use positive findings.
fn default_claude_transcripts(
    system: &Root,
    config: Option<&Path>,
    conversations: impl Iterator<Item = String>,
) -> HashSet<String> {
    let mut pending: HashSet<_> = conversations.collect();
    let mut present = HashSet::new();
    if pending.is_empty() {
        return present;
    }
    let projects = config
        .and_then(|config| config.canonicalize().ok())
        .and_then(|config| system_relative(&config).ok())
        .and_then(|config| {
            fs_safety::open_directory_beneath(system, &config.join("projects")).ok()
        });
    let Some(projects) = projects else {
        return present;
    };
    let _ = fs_safety::any_entry_within(&projects, |project| {
        if let Ok(project) = fs_safety::open_directory_beneath(&projects, Path::new(project)) {
            let _ = fs_safety::any_entry_within(&project, |name| {
                if let Some(session) = name.to_str().and_then(|name| name.strip_suffix(".jsonl"))
                    && pending.contains(session)
                    && fs_safety::metadata_beneath(&project, Path::new(name))
                        .is_ok_and(|metadata| metadata.is_file())
                    && let Some(session) = pending.take(session)
                {
                    present.insert(session);
                }
                pending.is_empty()
            });
        }
        pending.is_empty()
    });
    present
}

/// The kinds of saved facts collected here, and whose conversations they
/// keep.
const KINDS: [(&str, Provider); 6] = [
    (BLOCKED_CALLS, Provider::Claude),
    (STOP_MARKERS, Provider::Claude),
    (CLAUDE_STOP_CAUSES, Provider::Claude),
    (QUESTIONS, Provider::Antigravity),
    (STOPPED_COMMANDS, Provider::Codex),
    (CODEX_STOP_CAUSES, Provider::Codex),
];

fn prune<G>(
    path: &Path,
    time: PassTime,
    budget: Usage,
    default_claude: Option<&Path>,
    hosted: impl Fn() -> Option<(HostedTranscriptSessions, G)>,
) -> io::Result<TranscriptPrune> {
    let now = time.wall;
    let root = match data_root(path, false) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(TranscriptPrune::Complete);
        }
        result => result?,
    };
    let locks = locks(&root)?;
    let Some(_guard) = try_lock(&locks, "maintenance")? else {
        return Ok(TranscriptPrune::Deferred);
    };
    let Some((initial_hosted, roster_guard)) = hosted() else {
        return Ok(TranscriptPrune::Deferred);
    };
    drop(roster_guard);
    let previous = last_pass(&locks)?;
    let mut age_evidence = time.age_evidence(previous.as_ref());
    let system = Root::open(Path::new("/"))?;
    let mut conversations = HashMap::new();
    for (kind_name, provider) in KINDS {
        let Ok(kind) = open_kind(&root, kind_name) else {
            continue;
        };
        fs_safety::any_entry_within(&kind, |name| {
            if let Some(name) = name.to_str()
                && provider.valid_scope(name)
                && let Ok(scope) = fs_safety::open_directory_beneath(&kind, Path::new(name))
                && require_storage_child(&kind, &scope).is_ok()
            {
                let conversation = conversations
                    .entry((provider, name.to_owned()))
                    .or_insert_with(|| Conversation {
                        provider,
                        name: name.to_owned(),
                        scopes: Vec::new(),
                        latest: SystemTime::UNIX_EPOCH,
                        usage: Usage::default(),
                        has_facts: false,
                    });
                if let Err(error) =
                    inventory(&scope, kind_name, conversation, now, &mut age_evidence)
                {
                    tracing::debug!(%error, "Could not inventory a saved transcript scope");
                }
            }
            false
        })
        .map_err(io_error)?;
    }

    let allow_age = matches!(age_evidence, AgeEvidence::Trusted);
    // A floor older than any expiry no longer protects anything.
    let age_floor = previous
        .as_ref()
        .and_then(|anchor| anchor.age_floor)
        .filter(|floor| {
            now.duration_since(*floor)
                .map_or(true, |age| age <= MAX_AGE)
        });
    let stamp = if allow_age {
        now
    } else {
        tracing::warn!("Skipping age-based transcript cleanup because the clock changed");
        // Stamp markers in the trusted frame: older daemons treat a recent
        // file as evidence that a jump was real.
        previous
            .as_ref()
            .expect("untrusted time requires a prior pass")
            .trusted
            .wall
    };
    let mut usage = Usage::default();
    for conversation in conversations.values_mut() {
        if let Err(error) = conversation.maintain(&root, &locks, stamp, allow_age) {
            tracing::debug!(%error, "Could not maintain a saved transcript scope");
        }
        usage.add(conversation.usage);
    }

    let under_pressure = usage.exceeds(budget);
    let eligible = |conversation: &Conversation| {
        !conversation.scopes.is_empty()
            && !conversation.legacy()
            && !initial_hosted.contains(conversation)
            && (under_pressure || (allow_age && conversation.age(now, age_floor) >= ORPHAN_GRACE))
    };
    let default_present = default_claude_transcripts(
        &system,
        default_claude,
        conversations
            .values()
            .filter(|conversation| {
                conversation.provider == Provider::Claude
                    && eligible(conversation)
                    && conversation.has_facts
                    && conversation
                        .scopes
                        .iter()
                        .any(|scope| scope.source.is_none())
            })
            .map(|conversation| conversation.name.clone()),
    );
    let evict = |conversation: &Conversation| match conversation.evict(&root, &locks, now, || {
        let (roster, guard) = hosted()?;
        Some((roster.contains(conversation), guard))
    }) {
        Ok(result) => result,
        Err(error) => {
            tracing::debug!(%error, "Could not evict a saved transcript scope");
            Eviction::default()
        }
    };
    let mut age = Evictions::default();
    let mut quota = Evictions::default();
    let mut status = TranscriptPrune::Complete;
    let mut retained = Vec::new();
    for conversation in conversations.into_values().filter(eligible) {
        let evidence = conversation.evidence(&system, default_present.contains(&conversation.name));
        if allow_age && conversation.expired(evidence, now, age_floor) {
            let eviction = evict(&conversation);
            if eviction.deferred {
                status = TranscriptPrune::Deferred;
            }
            if eviction.removed.entries > 0 {
                age.add(eviction.removed);
                usage.subtract(eviction.removed);
                continue;
            }
        }
        retained.push((evidence, conversation));
    }

    // Give a deferred eviction another pass before reclaiming from a lower priority.
    if status == TranscriptPrune::Complete && usage.exceeds(budget) {
        retained.sort_unstable_by(|(left_evidence, left), (right_evidence, right)| {
            (left_evidence, left.latest, left.provider, &left.name).cmp(&(
                right_evidence,
                right.latest,
                right.provider,
                &right.name,
            ))
        });
        for (_, conversation) in retained {
            if !usage.exceeds(budget) {
                break;
            }
            let eviction = evict(&conversation);
            if eviction.removed.entries > 0 {
                quota.add(eviction.removed);
                usage.subtract(eviction.removed);
            }
            if eviction.deferred {
                status = TranscriptPrune::Deferred;
                break;
            }
        }
    }
    if age.conversations > 0 || quota.conversations > 0 {
        tracing::info!(
            age_conversations = age.conversations,
            age_entries = age.usage.entries,
            age_bytes = age.usage.bytes,
            quota_conversations = quota.conversations,
            quota_entries = quota.usage.entries,
            quota_bytes = quota.usage.bytes,
            "pruned saved transcript records"
        );
    }
    if allow_age {
        save_clock_anchor(
            &locks,
            &ClockAnchor {
                trusted: time,
                rebased: None,
                age_floor,
            },
        )?;
    } else if let Some(anchor) = previous
        && time.moved_far_from(anchor.baseline())
    {
        // Measure later passes from this clock, but age nothing from
        // before it. Older daemons keep reading the trusted baseline.
        save_clock_anchor(
            &locks,
            &ClockAnchor {
                trusted: anchor.trusted,
                rebased: Some(time),
                age_floor: Some(now),
            },
        )?;
    }
    Ok(status)
}

#[cfg(test)]
pub(in crate::chat::protocol) fn collect_fixture(path: &Path, now: SystemTime) -> io::Result<()> {
    prune(
        path,
        PassTime {
            wall: now,
            boot: None,
        },
        BUDGET,
        None,
        || Some((HostedTranscriptSessions::default(), ())),
    )
    .map(drop)
}

#[cfg(test)]
mod tests;
