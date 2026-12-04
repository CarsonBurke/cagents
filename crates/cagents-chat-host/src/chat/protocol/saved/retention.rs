//! Keep a conversation's supplemental facts together. A collection pass
//! lets confirmed provider transcripts keep their facts until storage pressure.
//! Missing sessions are eligible after a day, and inconclusive or unrecorded
//! sessions after 90 days. Reopening renews that window. The budget counts
//! both allocated and apparent file size, and collection skips hosted chats.
use super::{
    ACCESSED, BLOCKED_CALLS, Metadata, QUESTIONS, Root, SOURCE, STOP_MARKERS, Source, data_root,
    fs_safety, io_error, lock, lock_name, locks, private_file, publish, publish_accessed,
    read_bytes, read_source, require_owned, root, same_inode, system_relative,
};
use crate::{
    agent::claude::TranscriptPresence,
    chat::{
        Launch,
        protocol::{HostedTranscriptLaunches, TranscriptPrune},
    },
};
use serde::{Deserialize, Serialize};
use std::{
    cell::OnceCell,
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
    #[serde(flatten)]
    trusted: PassTime,
    /// The first time a rejected interval could have started dating writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    suspect_since: Option<SystemTime>,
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
        let previous = &anchor.trusted;
        let Ok(wall) = self.wall.duration_since(previous.wall) else {
            // Preserve the trusted baseline so correcting this clock later
            // does not look like a large forward jump.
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
        let Some(boot_wall) = self.inferred_boot_wall() else {
            return Untrusted;
        };
        let cutoff = anchor
            .suspect_since
            .map_or(boot_wall, |since| since.min(boot_wall));
        match (
            boot_wall.duration_since(SystemTime::UNIX_EPOCH),
            cutoff.duration_since(SystemTime::UNIX_EPOCH),
        ) {
            (Ok(boot_wall), Ok(cutoff)) => AgeEvidence::NeedsPreBootWrite { boot_wall, cutoff },
            _ => Untrusted,
        }
    }
}

enum AgeEvidence {
    Trusted,
    NeedsPreBootWrite {
        boot_wall: Duration,
        cutoff: Duration,
    },
    Untrusted,
}

impl AgeEvidence {
    fn observe(&mut self, file: &Metadata, modified: SystemTime) {
        // A write after a jump on this boot cannot corroborate the jump.
        // Check ctime too so a newly published file with a backdated mtime
        // (including our own access marker) cannot supply that evidence.
        if let Self::NeedsPreBootWrite { boot_wall, cutoff } = *self
            && let Ok(modified) = modified.duration_since(SystemTime::UNIX_EPOCH)
            && modified < cutoff
            && boot_wall - modified <= CLOCK_JUMP
            && u64::try_from(file.ctime()).is_ok_and(|seconds| {
                (seconds, file.ctime_nsec()) < (cutoff.as_secs(), i64::from(cutoff.subsec_nanos()))
            })
        {
            *self = Self::Trusted;
        }
    }
}

pub(in crate::chat::protocol) fn collect<G>(
    hosted: impl Fn() -> Option<(HostedTranscriptLaunches, G)>,
) -> io::Result<TranscriptPrune> {
    if let Some(path) = root() {
        let claude = std::env::home_dir().map(|home| home.join(".claude"));
        let projected = OnceCell::new();
        return prune(
            &path,
            PassTime::current(),
            BUDGET,
            claude.as_deref(),
            hosted,
            |roster| {
                let HostedTranscriptLaunches {
                    launches,
                    antigravity_home_unknown,
                } = roster;
                // Only the initial roster is resolved on disk, before any
                // session stripe is held. New Antigravity launches protect
                // their known UUIDs and defer ambiguous legacy scopes.
                let known = projected.get_or_init(|| {
                    let mut known = HashMap::<String, Vec<(Launch, String)>>::new();
                    for launch in launches
                        .iter()
                        .filter(|launch| launch.provider == crate::agent::Provider::Antigravity)
                    {
                        if let Some(session) = &launch.session_id
                            && let Some(scope) =
                                super::super::acp::hosted_transcript_scope(&path, launch)
                        {
                            known
                                .entry(session.clone())
                                .or_default()
                                .push((launch.clone(), scope));
                        }
                    }
                    known
                });
                let mut scopes = HostedScopes::from_launches(&launches, |launch| {
                    known
                        .get(launch.session_id.as_ref()?)?
                        .iter()
                        .find(|(known, _)| known == launch)
                        .map(|(_, scope)| scope.clone())
                });
                scopes.antigravity_home_unknown |= antigravity_home_unknown;
                scopes
            },
        );
    }
    Ok(TranscriptPrune::Complete)
}

#[derive(Default)]
struct HostedScopes {
    claude: HashSet<String>,
    antigravity: HashSet<String>,
    antigravity_sessions: HashSet<uuid::Uuid>,
    antigravity_home_unknown: bool,
}

impl HostedScopes {
    fn from_launches(
        launches: &[Launch],
        antigravity_scope: impl Fn(&Launch) -> Option<String>,
    ) -> Self {
        let mut hosted = Self::default();
        for launch in launches {
            let Some(session) = &launch.session_id else {
                continue;
            };
            match launch.provider {
                crate::agent::Provider::Claude => {
                    hosted.claude.insert(session.clone());
                }
                crate::agent::Provider::Antigravity => {
                    if let Ok(id) = uuid::Uuid::try_parse(session) {
                        hosted.antigravity_sessions.insert(id);
                    }
                    if let Some(scope) = antigravity_scope(launch) {
                        hosted.antigravity.insert(scope);
                    } else {
                        // An unavailable account cannot identify its older,
                        // hashed records. Defer Antigravity until it is available.
                        hosted.antigravity_home_unknown = true;
                    }
                }
                _ => {}
            }
        }
        hosted
    }

    fn contains(&self, conversation: &Conversation) -> bool {
        match conversation.provider {
            Provider::Claude => self.claude.contains(&conversation.name),
            Provider::Antigravity => {
                self.antigravity.contains(&conversation.name)
                    || conversation.scopes.iter().any(|scope| match &scope.source {
                        Some(Source::Antigravity { session, .. }) => {
                            self.antigravity_sessions.contains(session)
                        }
                        _ => self.antigravity_home_unknown,
                    })
            }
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
}

impl Provider {
    fn valid_scope(self, scope: &str) -> bool {
        match self {
            Self::Claude => {
                scope.len() == 36
                    && uuid::Uuid::try_parse(scope).is_ok()
                    && !scope.bytes().any(|byte| byte.is_ascii_uppercase())
            }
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

enum Eviction {
    Skipped,
    Deferred,
    Removed(Usage),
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

    fn expired(&self, evidence: Evidence, now: SystemTime) -> bool {
        let age = now.duration_since(self.latest).unwrap_or_default();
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
        hosted: impl FnOnce() -> Option<(bool, G)>,
    ) -> io::Result<Eviction> {
        let name = lock_name(&self.name);
        let Some(_guard) = try_lock(locks, &name)? else {
            return Ok(Eviction::Skipped);
        };
        // A writer can publish the other Claude kind after inventory. The
        // session lock covers even a kind whose directory did not exist yet.
        if self.provider == Provider::Claude
            && [BLOCKED_CALLS, STOP_MARKERS].into_iter().any(|kind| {
                self.scopes.iter().all(|scope| scope.kind != kind)
                    && open_scope(root, kind, &self.name).is_ok()
            })
        {
            return Ok(Eviction::Skipped);
        }
        let mut scopes = Vec::new();
        for candidate in &self.scopes {
            let (kind, scope) = match open_scope(root, candidate.kind, &self.name) {
                Ok(opened) => opened,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Eviction::Skipped);
                }
                Err(error) => return Err(error),
            };
            if !unchanged(&candidate.metadata, &scope.metadata()?) {
                return Ok(Eviction::Skipped);
            }
            scopes.push((kind, scope, &candidate.metadata));
        }
        let mut ready = Vec::new();
        for (kind, scope, metadata) in scopes {
            let mut names = Vec::new();
            let mut source = None;
            let legacy_writer = fs_safety::any_entry_within(&scope, |name| {
                if managed_file(name)
                    && let Some(file) = private_metadata(&scope, name)
                {
                    // Older retained actors can still be publishing without
                    // the session lock. Leave their recent temp files alone.
                    if legacy_temp_name(name) && !old_temp(&file, now) {
                        return true;
                    }
                    if name == SOURCE {
                        source = Some((name.to_owned(), Usage::entry(&file)));
                    } else {
                        names.push((name.to_owned(), Usage::entry(&file)));
                    }
                }
                false
            })
            .map_err(io_error)?;
            if legacy_writer {
                return Ok(Eviction::Skipped);
            }
            // Keep the orphan evidence if removing a fact fails partway.
            names.extend(source);
            ready.push((kind, scope, metadata, names));
        }
        let Some((is_hosted, roster_guard)) = hosted() else {
            return Ok(Eviction::Deferred);
        };
        if is_hosted {
            return Ok(Eviction::Skipped);
        }
        let mut removed = Usage::default();
        let result = (|| {
            // Keep registration excluded until its first load cannot race a
            // deletion. Inventory, provider probes and directory cleanup all
            // run outside the host lock.
            for (_, scope, _, names) in &ready {
                for (name, usage) in names {
                    fs_safety::unlink_within(scope, name).map_err(io_error)?;
                    removed.add(*usage);
                }
            }
            Ok::<_, io::Error>(())
        })();
        drop(roster_guard);
        if let Err(error) = result {
            if removed.entries == 0 {
                return Err(error);
            }
            tracing::warn!(entries = removed.entries, bytes = removed.bytes, %error, "Saved transcript eviction was partial");
            return Ok(Eviction::Removed(removed));
        }
        for (kind, scope, inventory, _) in ready {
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
                    removed.add_entry(inventory);
                }
                Ok::<_, io::Error>(())
            })();
            if let Err(error) = cleanup {
                tracing::debug!(%error, "Could not remove an empty saved transcript scope");
            }
        }
        Ok(if removed.entries == 0 {
            Eviction::Skipped
        } else {
            Eviction::Removed(removed)
        })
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

fn legacy_temp_name(name: &OsStr) -> bool {
    name.as_encoded_bytes()
        .strip_prefix(b".tmp")
        .is_some_and(|suffix| suffix.len() == 6 && suffix.iter().all(u8::is_ascii_alphanumeric))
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

fn prune<T, G>(
    path: &Path,
    time: PassTime,
    budget: Usage,
    default_claude: Option<&Path>,
    hosted: impl Fn() -> Option<(T, G)>,
    project: impl Fn(T) -> HostedScopes,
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
    let initial_hosted = project(initial_hosted);
    let mut previous = last_pass(&locks)?;
    let mut age_evidence = time.age_evidence(previous.as_ref());
    let system = Root::open(Path::new("/"))?;
    let mut conversations = HashMap::new();
    for (kind_name, provider) in [
        (BLOCKED_CALLS, Provider::Claude),
        (STOP_MARKERS, Provider::Claude),
        (QUESTIONS, Provider::Antigravity),
    ] {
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
    let stamp = if allow_age {
        now
    } else {
        tracing::warn!("Skipping age-based transcript cleanup because the clock changed");
        let anchor = previous
            .as_mut()
            .expect("untrusted time requires a prior pass");
        let wall = anchor.trusted.wall;
        if now
            .duration_since(wall)
            .is_ok_and(|elapsed| elapsed > CLOCK_JUMP)
        {
            // Keep the trusted baseline and remember the rejected interval.
            // A fact written on this boot must not validate the jump after reboot.
            let cutoff = time.inferred_boot_wall().unwrap_or(wall).max(wall);
            if anchor.suspect_since.is_none_or(|since| cutoff < since) {
                anchor.suspect_since = Some(cutoff);
                save_clock_anchor(&locks, anchor)?;
            }
        }
        wall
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
            && (under_pressure
                || (allow_age
                    && now.duration_since(conversation.latest).unwrap_or_default() >= ORPHAN_GRACE))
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
        Some((project(roster).contains(conversation), guard))
    }) {
        Ok(result) => result,
        Err(error) => {
            tracing::debug!(%error, "Could not evict a saved transcript scope");
            Eviction::Skipped
        }
    };
    let mut age = Evictions::default();
    let mut quota = Evictions::default();
    let mut status = TranscriptPrune::Complete;
    let mut retained = Vec::new();
    for conversation in conversations.into_values().filter(eligible) {
        let evidence = conversation.evidence(&system, default_present.contains(&conversation.name));
        if allow_age && conversation.expired(evidence, now) {
            match evict(&conversation) {
                Eviction::Skipped => {}
                Eviction::Deferred => status = TranscriptPrune::Deferred,
                Eviction::Removed(removed) => {
                    age.add(removed);
                    usage.subtract(removed);
                    continue;
                }
            }
        }
        retained.push((evidence, conversation));
    }

    if usage.exceeds(budget) {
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
            match evict(&conversation) {
                Eviction::Skipped => {}
                Eviction::Deferred => status = TranscriptPrune::Deferred,
                Eviction::Removed(removed) => {
                    quota.add(removed);
                    usage.subtract(removed);
                }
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
                suspect_since: None,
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
        || Some((HostedScopes::default(), ())),
        std::convert::identity,
    )
    .map(drop)
}

#[cfg(test)]
mod tests;
