//! Keep a conversation's supplemental facts together. A collection pass
//! lets confirmed provider transcripts keep their facts until storage pressure.
//! Missing sessions are eligible after a day, and inconclusive or unrecorded
//! sessions after 90 days. Reopening renews that window. The budget counts
//! both allocated and apparent file size, and collection skips hosted chats.
use super::{
    ACCESSED, BLOCKED_CALLS, Metadata, QUESTIONS, Root, SOURCE, STOP_MARKERS, Source, data_root,
    fs_safety, io_error, lock, lock_name, locks, private_file, read_source, require_owned, root,
    same_inode, system_relative,
};
use crate::{agent::claude::TranscriptPresence, chat::Launch};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, SystemTime},
};

const MAX_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);
const ORPHAN_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
const BUDGET: Usage = Usage {
    bytes: 128 * 1024 * 1024,
    entries: 16_384,
};
pub(in crate::chat::protocol) fn collect(
    hosted: impl FnOnce() -> Option<Vec<Launch>>,
) -> io::Result<()> {
    if let Some(path) = root() {
        prune(&path, SystemTime::now(), BUDGET, || {
            Some(HostedScopes::from_launches(&path, &hosted()?))
        })?;
    }
    Ok(())
}

#[derive(Default)]
struct HostedScopes {
    claude: HashSet<String>,
    antigravity: HashSet<String>,
    antigravity_sessions: HashSet<uuid::Uuid>,
    antigravity_home_unknown: bool,
}

impl HostedScopes {
    fn from_launches(path: &Path, launches: &[Launch]) -> Self {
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
                    if let Some(scope) = super::super::acp::hosted_transcript_scope(path, launch) {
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
    fn add_entry(&mut self, metadata: &Metadata) {
        self.add(Self {
            bytes: metadata.len().max(metadata.blocks().saturating_mul(512)),
            entries: 1,
        });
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
            Source::Claude { cwd, inode, .. } => {
                let presence = crate::agent::claude::transcript_presence(&home, cwd, name);
                // An unmounted directory can leave another inode at the same
                // path. Its files can establish presence, but not absence.
                if presence == Missing
                    && !home
                        .metadata()
                        .is_ok_and(|metadata| Some(metadata.ino()) == *inode)
                {
                    Unknown
                } else {
                    presence
                }
            }
            Source::Antigravity { inode, session, .. } => {
                if !home
                    .metadata()
                    .is_ok_and(|metadata| metadata.ino() == *inode)
                {
                    return Unknown;
                }
                let path = Path::new("conversations").join(format!("{session}.db"));
                match fs_safety::metadata_beneath(&home, &path) {
                    Ok(metadata) if metadata.is_file() => Present,
                    Err(error) if error.is_not_found() => Missing,
                    _ => Unknown,
                }
            }
        }
    }
}

struct Candidate {
    kind: &'static str,
    metadata: Metadata,
    source: Option<Source>,
}

struct Conversation {
    provider: Provider,
    name: String,
    scopes: Vec<Candidate>,
    latest: SystemTime,
    usage: Usage,
    has_facts: bool,
}

impl Conversation {
    fn expired(&self, system: &Root, now: SystemTime) -> bool {
        let age = now.duration_since(self.latest).unwrap_or_default();
        if age < ORPHAN_GRACE {
            return false;
        }
        if !self.has_facts {
            return true;
        }
        use TranscriptPresence::{Missing, Present, Unknown};
        let mut presence = None;
        for source in self.scopes.iter().filter_map(|scope| scope.source.as_ref()) {
            match self.provider.source_presence(system, &self.name, source) {
                Present => return false,
                Unknown => presence = Some(Unknown),
                Missing if presence.is_none() => presence = Some(Missing),
                Missing => {}
            }
        }
        presence == Some(Missing) || age >= MAX_AGE
    }

    fn evict(&self, root: &Root, locks: &Root, now: SystemTime) -> io::Result<bool> {
        let name = lock_name(&self.name);
        let Some(_guard) = try_lock(locks, &name)? else {
            return Ok(false);
        };
        // A writer can publish the other Claude kind after inventory. The
        // session lock covers even a kind whose directory did not exist yet.
        if self.provider == Provider::Claude
            && [BLOCKED_CALLS, STOP_MARKERS].into_iter().any(|kind| {
                self.scopes.iter().all(|scope| scope.kind != kind)
                    && open_scope(root, kind, &self.name).is_ok()
            })
        {
            return Ok(false);
        }
        let mut scopes = Vec::new();
        for candidate in &self.scopes {
            let (kind, scope) = match open_scope(root, candidate.kind, &self.name) {
                Ok(opened) => opened,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            };
            if !unchanged(&candidate.metadata, &scope.metadata()?) {
                return Ok(false);
            }
            scopes.push((kind, scope));
        }
        let mut ready = Vec::new();
        for (kind, scope) in scopes {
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
                        source = Some(name.to_owned());
                    } else {
                        names.push(name.to_owned());
                    }
                }
                false
            })
            .map_err(io_error)?;
            if legacy_writer {
                return Ok(false);
            }
            // Keep the orphan evidence if removing a fact fails partway.
            names.extend(source);
            ready.push((kind, scope, names));
        }
        let mut removed = 0;
        let result = (|| {
            for (kind, scope, names) in ready {
                for name in names {
                    fs_safety::unlink_within(&scope, &name).map_err(io_error)?;
                    removed += 1;
                }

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
                }
            }
            Ok::<_, io::Error>(())
        })();
        if let Err(error) = &result
            && removed > 0
        {
            tracing::warn!(removed, %error, "Saved transcript eviction was partial");
        }
        result?;
        Ok(true)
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
    locks: &Root,
    kind: &'static str,
    conversation: &mut Conversation,
    now: SystemTime,
) -> io::Result<()> {
    let mut metadata = scope.metadata()?;
    let mut usage = Usage::default();
    let mut stale_temps = Vec::new();
    let mut latest = None;
    fs_safety::any_entry_within(scope, |name| {
        if !managed_file(name) {
            return false;
        }
        if let Some(file) = private_metadata(scope, name) {
            usage.add_entry(&file);
            let is_fact = fact_name(name);
            conversation.has_facts |= is_fact;
            if (is_fact || name == SOURCE || name == ACCESSED)
                && let Ok(modified) = file.modified()
            {
                latest = Some(latest.unwrap_or(modified).max(modified));
            }
            if temp_name(name) && old_temp(&file, now) {
                stale_temps.push((name.to_owned(), file));
            }
        }
        false
    })
    .map_err(io_error)?;

    let latest = latest.unwrap_or(metadata.modified()?);
    if !stale_temps.is_empty()
        && let Some(_guard) = try_lock(locks, &lock_name(&conversation.name))?
        && unchanged(&metadata, &scope.metadata()?)
    {
        for (name, file) in stale_temps {
            if private_metadata(scope, &name).is_some_and(|named| unchanged(&file, &named))
                && fs_safety::unlink_within(scope, &name).is_ok()
            {
                let mut reclaimed = Usage::default();
                reclaimed.add_entry(&file);
                usage.subtract(reclaimed);
            }
        }
        metadata = scope.metadata()?;
    }
    usage.add_entry(&metadata);
    conversation.latest = conversation.latest.max(latest);
    conversation.usage.add(usage);
    conversation.scopes.push(Candidate {
        kind,
        metadata,
        source: read_source(scope),
    });
    Ok(())
}

fn prune(
    path: &Path,
    now: SystemTime,
    budget: Usage,
    hosted: impl FnOnce() -> Option<HostedScopes>,
) -> io::Result<()> {
    let root = match data_root(path, false) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let locks = locks(&root)?;
    let Some(_guard) = try_lock(&locks, "maintenance")? else {
        return Ok(());
    };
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
                if let Err(error) = inventory(&scope, &locks, kind_name, conversation, now) {
                    tracing::debug!(%error, "Could not inventory a saved transcript scope");
                }
            }
            false
        })
        .map_err(io_error)?;
    }

    // Take the daemon's roster after the filesystem walk, close to eviction.
    let Some(hosted) = hosted() else {
        return Ok(());
    };
    let mut usage = Usage::default();
    let mut retained = Vec::new();
    for conversation in conversations.into_values() {
        if conversation.scopes.is_empty() {
            continue;
        }
        if hosted.contains(&conversation) {
            usage.add(conversation.usage);
            continue;
        }
        if conversation.expired(&system, now) && evict(&conversation, &root, &locks, now) {
            continue;
        }
        usage.add(conversation.usage);
        retained.push(conversation);
    }

    if usage.exceeds(budget) {
        retained.sort_unstable_by(|left, right| {
            (left.latest, left.provider, &left.name).cmp(&(
                right.latest,
                right.provider,
                &right.name,
            ))
        });
        for conversation in retained {
            if !usage.exceeds(budget) {
                break;
            }
            if evict(&conversation, &root, &locks, now) {
                usage.subtract(conversation.usage);
            }
        }
    }
    Ok(())
}

fn evict(conversation: &Conversation, root: &Root, locks: &Root, now: SystemTime) -> bool {
    match conversation.evict(root, locks, now) {
        Ok(deleted) => deleted,
        Err(error) => {
            tracing::debug!(%error, "Could not evict a saved transcript scope");
            false
        }
    }
}

#[cfg(test)]
pub(in crate::chat::protocol) fn collect_fixture(path: &Path, now: SystemTime) -> io::Result<()> {
    prune(path, now, BUDGET, || Some(HostedScopes::default()))
}

#[cfg(test)]
mod tests;
