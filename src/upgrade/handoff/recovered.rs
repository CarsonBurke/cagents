use super::*;
use crate::digest::sha256_hex;
use std::collections::BTreeMap;

// Keep the v1 report readable by the previous installation. An entry's
// optional archive stamp is understood only by readers which can resolve it.
pub(super) const RECOVERED_FILE: &str = "daemon-upgrade.recovered.json";
const ARCHIVE_PREFIX: &str = "daemon-upgrade.recovered.";
const BINDINGS_FILE: &str = "daemon-upgrade.recovered-bindings.json";
/// Recovered chats their serving daemon closed on purpose, as part of
/// carrying a retired feature over. Closing a chat forgets its recovered
/// entry, so this is the update verifier's only evidence that the daemon it
/// handed the chat to received it and retired it, rather than lost it.
const RETIRED_FILE: &str = "daemon-upgrade.recovered-retired.json";
const RETIRED_VERSION: u16 = 1;

// A lease-holding daemon can open several Store handles during recovery.
// Serialize publication, retirement and collection across those handles.
#[cfg(any(feature = "host", test))]
static RECOVERED_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveredChat {
    pub evidence: Chat,
    pub replacement: chat::Session,
    #[serde(default)]
    pub aliases: Vec<chat::Session>,
}

/// Why a serving daemon closed a recovered chat itself. Only a reason named
/// here accounts for a chat an update's census expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    /// The Permission reviewer's own agents, closed when its built-in
    /// automation takes over from it.
    LegacyPermissionReviewer,
    /// An automation's agent, stopped or closed once its run finished, its
    /// reuse time ran out or its automation changed or moved.
    AutomationRelease,
    /// A provider left idle past its prompt cache, stopped to free its
    /// resources until the conversation is next used.
    IdleProvider,
    /// An idle provider nobody was looking at, stopped to make room for a
    /// chat starting on a full daemon.
    CapacityLimit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredChat {
    reason: CloseReason,
    /// The recovered entry as it stood when the chat was closed: the exact
    /// replacement its daemon served and the sources it was issued for.
    entry: RecoveredChat,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredReport {
    version: u16,
    retired: Vec<RetiredChat>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredChat {
    #[serde(flatten)]
    pub(super) entry: RecoveredChat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive: Option<ArchiveStamp>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct ArchiveStamp {
    lineage: uuid::Uuid,
    revision: u64,
}

fn archive_directory(lineage: uuid::Uuid) -> String {
    format!("{ARCHIVE_PREFIX}{lineage}")
}

// A previous release may rewrite v1 and discard its extra fields. Retain
// both sides of publication here so either exact v1 head can still find its
// archive after rollback. A binding alone cannot prove a replacement.
#[derive(Serialize, Deserialize)]
struct ArchiveBinding {
    replacement: chat::Session,
    stamp: ArchiveStamp,
}

impl ArchiveBinding {
    #[cfg(any(feature = "host", test))]
    fn for_chat(saved: &StoredChat) -> Option<Self> {
        Some(Self {
            replacement: saved.entry.replacement.clone(),
            stamp: saved.archive?,
        })
    }

    fn matches(&self, entry: &RecoveredChat) -> bool {
        self.replacement == entry.replacement
            || (self.replacement.launch == entry.replacement.launch
                && chat::is_upgrade_recovery(&self.replacement, &entry.replacement)
                && entry
                    .issued()
                    .any(|(source, launch)| same_issued_source(source, launch, &self.replacement)))
    }
}

#[derive(Default, Serialize, Deserialize)]
struct ProofShard {
    launches: Vec<chat::Launch>,
    sources: Vec<ArchivedSource>,
}

#[derive(Serialize, Deserialize)]
struct ArchivedSource {
    // An older reader may have opened the head before this shard was written.
    // It can use only sources made visible by that exact head.
    published_at: u64,
    source: chat::Session,
    launch: usize,
}

impl ProofShard {
    #[cfg(any(feature = "host", test))]
    fn insert(&mut self, published_at: u64, source: &ChatSource) {
        let launch = self
            .launches
            .iter()
            .position(|launch| *launch == source.launch)
            .unwrap_or_else(|| {
                self.launches.push(source.launch.clone());
                self.launches.len() - 1
            });
        if !self
            .sources
            .iter()
            .any(|entry| entry.source == source.source && entry.launch == launch)
        {
            self.sources.push(ArchivedSource {
                published_at,
                source: source.source.clone(),
                launch,
            });
        }
    }
}

fn proof_file(proof: &HostSessionProof) -> Result<String, String> {
    let bytes = serde_json::to_vec(proof).map_err(|error| error.to_string())?;
    Ok(format!("{}.json", sha256_hex(bytes)))
}

fn archive_store(root: &fs_safety::Root, lineage: uuid::Uuid) -> Result<Option<Store>, String> {
    let directory =
        match fs_safety::open_directory_beneath(root, Path::new(&archive_directory(lineage))) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
    let metadata = directory.metadata().map_err(|error| error.to_string())?;
    if metadata.uid() != crate::daemon::current_uid() || metadata.mode() & 0o077 != 0 {
        return Err("Recovered conversation archive is not privately owned".into());
    }
    Ok(Some(Store::from_root(directory)))
}

fn read_shard(
    archive: &Store,
    name: &str,
    id: crate::model::TerminalId,
    proof: &HostSessionProof,
) -> Result<ProofShard, String> {
    let Some(bytes) = archive.read_named(name)? else {
        return Ok(ProofShard::default());
    };
    let shard: ProofShard = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if shard.sources.iter().any(|source| {
        source.source.id != id
            || source.source.proof.as_ref() != Some(proof)
            || source.launch >= shard.launches.len()
    }) {
        return Err("Recovered conversation shard has inconsistent source ownership".into());
    }
    Ok(shard)
}

/// Completed lineage can verify a listed replacement. It cannot restore or
/// attach a conversation. Historical entries are read by source proof.
#[derive(Debug, Default)]
pub struct RecoveredChats {
    entries: BTreeMap<crate::model::TerminalId, StoredChat>,
    retired: Vec<RetiredChat>,
    root: Option<fs_safety::Root>,
    #[cfg(all(target_os = "macos", feature = "host"))]
    observations: Vec<RecoveredChat>,
}

impl RecoveredChat {
    fn issued(&self) -> impl Iterator<Item = (&chat::Session, &chat::Launch)> {
        let launch = &self.evidence.launch;
        self.evidence
            .previous_sources
            .iter()
            .map(|previous| (&previous.source, &previous.launch))
            .chain(self.aliases.iter().map(move |source| (source, launch)))
            .chain([(&self.evidence.source, launch), (&self.replacement, launch)])
    }

    #[cfg(any(feature = "host", test))]
    fn follows(&self, replacement: &chat::Session) -> bool {
        follows_published_chat(&self.evidence, replacement)
            || self
                .issued()
                .any(|(source, launch)| same_issued_source(source, launch, replacement))
    }

    #[cfg(any(feature = "host", test))]
    fn continues_launch(&self, previous: &Self) -> bool {
        same_recovery_launch(&self.evidence.launch, &previous.evidence.launch)
            || (previous.replacement.has_unnamed_retained_actor()
                && self.evidence.source.native_continuity.retains_provider()
                && self.evidence.previous_sources.iter().any(|alias| {
                    alias.source == previous.replacement
                        && alias.launch == self.evidence.launch
                        && validate_chat_source(&alias.source, &alias.launch).is_ok()
                }))
    }

    #[cfg(any(feature = "host", test, target_os = "macos"))]
    fn issued_sources(&self) -> impl Iterator<Item = ChatSource> {
        self.issued().map(|(source, launch)| ChatSource {
            source: source.clone(),
            launch: launch.clone(),
        })
    }
}

#[cfg(any(feature = "host", test))]
fn same_recovery_launch(left: &chat::Launch, right: &chat::Launch) -> bool {
    left == right
        || (left.provider == right.provider
            && left.session_id == right.session_id
            && left.draft_model == right.draft_model
            && left
                .terminal_recipe()
                .is_some_and(|recipe| Some(recipe) == right.terminal_recipe()))
}

#[cfg(any(feature = "host", test))]
impl Chat {
    /// Derive recovery aliases after the exact issued source and its effective
    /// launch have been validated. The checkpoint itself keeps the issued
    /// source, including the former thread ID needed to prove its owner.
    pub fn restrict_recovery_lineage_to_confirmed_thread(&mut self) -> bool {
        let confirmed = &self.launch;
        if self.source.launch.session_id.is_none()
            || self.source.launch.session_id == confirmed.session_id
        {
            return false;
        }
        self.source
            .launch
            .session_id
            .clone_from(&confirmed.session_id);
        self.previous_sources.retain(|alias| {
            alias.source.launch.session_id == confirmed.session_id
                && same_recovery_launch(&alias.launch, confirmed)
        });
        true
    }
}

#[cfg(any(feature = "host", test))]
fn follows_published_chat(evidence: &Chat, replacement: &chat::Session) -> bool {
    let source = &evidence.source;
    same_issued_source(source, &evidence.launch, replacement)
        || changes_codex_presentation(source, &evidence.launch, replacement)
}

#[cfg(any(feature = "host", test))]
fn changes_codex_presentation(
    source: &chat::Session,
    launch: &chat::Launch,
    replacement: &chat::Session,
) -> bool {
    // The host can change the terminal presentation of a reconnect-only Codex
    // conversation. It must still be the same issued chat and daemon proof.
    if source.proof != replacement.proof
        || !source
            .proof
            .as_ref()
            .is_some_and(HostSessionProof::is_complete)
        || source.launch.provider != crate::agent::Provider::Codex
        || source.native_continuity != chat::NativeContinuity::ReconnectOnly
        || source.terminal == replacement.terminal
    {
        return false;
    }
    let mut presentation = source.clone();
    presentation.terminal.clone_from(&replacement.terminal);
    same_issued_source(&presentation, launch, replacement)
}

fn same_issued_source(
    issued: &chat::Session,
    launch: &chat::Launch,
    source: &chat::Session,
) -> bool {
    if issued == source {
        return true;
    }
    if issued.launch.session_id == source.launch.session_id
        || launch.session_id != source.launch.session_id
        || issued.proof != source.proof
    {
        return false;
    }
    let mut confirmed = issued.clone();
    confirmed.launch.session_id.clone_from(&launch.session_id);
    confirmed == *source
}

#[derive(Default)]
struct VisibleSources {
    shard: ProofShard,
    revision: u64,
}

impl VisibleSources {
    fn iter(&self) -> impl Iterator<Item = (&chat::Session, &chat::Launch)> {
        self.shard
            .sources
            .iter()
            .filter(|source| source.published_at <= self.revision)
            .map(|source| (&source.source, &self.shard.launches[source.launch]))
    }
}

impl StoredChat {
    fn archived_sources(
        &self,
        root: Option<&fs_safety::Root>,
        source: &chat::Session,
    ) -> Result<VisibleSources, String> {
        let Some(((root, stamp), proof)) = root.zip(self.archive).zip(source.proof.as_ref()) else {
            return Ok(VisibleSources::default());
        };
        let archive = archive_store(root, stamp.lineage)?
            .ok_or("Published recovered conversation archive is missing")?;
        let shard = read_shard(&archive, &proof_file(proof)?, source.id, proof)?;
        Ok(VisibleSources {
            shard,
            revision: stamp.revision,
        })
    }

    fn proves(&self, root: Option<&fs_safety::Root>, source: &chat::Session) -> bool {
        self.has_source(root, source, |issued, launch| {
            same_issued_source(issued, launch, source)
        })
    }

    fn has_source(
        &self,
        root: Option<&fs_safety::Root>,
        source: &chat::Session,
        matches: impl Fn(&chat::Session, &chat::Launch) -> bool,
    ) -> bool {
        self.entry
            .issued()
            .any(|(issued, launch)| matches(issued, launch))
            || self.archived_sources(root, source).is_ok_and(|archived| {
                archived
                    .iter()
                    .any(|(issued, launch)| matches(issued, launch))
            })
    }
}

impl RecoveredChats {
    /// Add aliases the serving host authenticated with an adopted live holder.
    /// This only verifies a listed session and persists nothing.
    #[cfg(all(target_os = "macos", feature = "host"))]
    pub(crate) fn observe_live_adoption(
        &mut self,
        session: &chat::Session,
        sources: Vec<ChatSource>,
    ) {
        self.observations.push(RecoveredChat {
            evidence: Chat {
                source: session.clone(),
                launch: session.launch.clone(),
                previous_sources: sources,
            },
            replacement: session.clone(),
            aliases: Vec::new(),
        });
    }

    #[cfg(all(test, target_os = "macos", feature = "host"))]
    pub(super) fn fixture(entry: RecoveredChat) -> Self {
        Self {
            entries: [(
                entry.replacement.id,
                StoredChat {
                    entry,
                    archive: None,
                },
            )]
            .into(),
            ..Self::default()
        }
    }

    /// Use the issued descriptor of the exact first selected claimant. The
    /// caller supplies the separately authenticated cutover census.
    #[cfg(target_os = "macos")]
    pub(crate) fn reconnectable_codex(
        &self,
        originals: &[chat::Session],
        claimant: &HostSessionProof,
    ) -> Vec<Chat> {
        self.entries
            .values()
            .filter_map(|saved| {
                let entry = &saved.entry;
                let current = &entry.replacement;
                if current.launch.provider != crate::agent::Provider::Codex
                    || current.native_continuity != chat::NativeContinuity::ReconnectOnly
                    || current.terminal.is_some()
                    || !current.owns_codex_listener()
                    || current
                        .launch
                        .session_id
                        .as_deref()
                        .is_none_or(str::is_empty)
                {
                    return None;
                }
                let original = originals.iter().find(|source| source.id == current.id)?;
                if original.terminal.is_some()
                    || original.owned_codex_listener != current.owned_codex_listener
                    || original
                        .launch
                        .session_id
                        .as_ref()
                        .is_some_and(|thread| current.launch.session_id.as_ref() != Some(thread))
                    || entry.evidence.launch.session_id != current.launch.session_id
                    || !self.proves(original, current, claimant)
                {
                    return None;
                }
                let mut previous_sources = entry.issued_sources().collect::<Vec<_>>();
                if !previous_sources.iter().any(|previous| {
                    same_issued_source(&previous.source, &previous.launch, original)
                }) {
                    let archived = saved.archived_sources(self.root.as_ref(), original).ok()?;
                    previous_sources.extend(
                        archived
                            .iter()
                            .filter(|(source, launch)| same_issued_source(source, launch, original))
                            .map(|(source, launch)| ChatSource {
                                source: source.clone(),
                                launch: launch.clone(),
                            }),
                    );
                }
                Some(Chat {
                    source: current.clone(),
                    launch: entry.evidence.launch.clone(),
                    previous_sources,
                })
            })
            .collect()
    }

    #[cfg(feature = "host")]
    fn sources_for_live(
        &self,
        source: &chat::Session,
        replacement: &chat::Session,
    ) -> Result<Option<Vec<ChatSource>>, String> {
        let Some(saved) = self.entries.get(&replacement.id) else {
            return Ok(None);
        };
        let published = &saved.entry.replacement;
        if published.launch != replacement.launch
            || published.owned_codex_listener != replacement.owned_codex_listener
            || !(published == replacement
                || changes_codex_presentation(published, &published.launch, replacement)
                || chat::is_upgrade_recovery(published, replacement))
        {
            return Ok(None);
        }
        let matches = |(issued, launch): (&chat::Session, &chat::Launch)| {
            issued_chat_source_parts_match(issued, launch, source)
        };
        let copy = |(source, launch): (&chat::Session, &chat::Launch)| ChatSource {
            source: source.clone(),
            launch: launch.clone(),
        };
        let mut aliases = saved
            .entry
            .issued()
            .filter(|pair| matches(*pair))
            .map(copy)
            .collect::<Vec<_>>();
        if aliases.is_empty() {
            let archived = saved.archived_sources(self.root.as_ref(), source)?;
            aliases.extend(archived.iter().filter(|pair| matches(*pair)).map(copy));
        }
        Ok((!aliases.is_empty()).then_some(aliases))
    }

    /// Agent adoption also checks an exact issued chat with its terminal
    /// presentation removed. Keep this projection out of live pane resolution.
    #[cfg(feature = "host")]
    pub fn sources_for_agent(
        &self,
        source: &chat::Session,
        successor: &chat::Session,
    ) -> Result<Vec<ChatSource>, String> {
        let Some(saved) = self
            .entries
            .get(&successor.id)
            .filter(|saved| saved.entry.replacement == *successor)
        else {
            return Ok(Vec::new());
        };
        let archive = saved.archived_sources(self.root.as_ref(), source)?;
        Ok(saved
            .entry
            .issued()
            .chain(archive.iter())
            .filter(|(issued, launch)| {
                if issued.proof != source.proof {
                    return false;
                }
                if same_issued_source(issued, launch, source) {
                    return true;
                }
                if source.terminal.is_none() && issued.terminal.is_some() {
                    let mut unpaired = (*issued).clone();
                    unpaired.terminal = None;
                    return same_issued_source(&unpaired, launch, source);
                }
                false
            })
            .map(|(source, launch)| ChatSource {
                source: source.clone(),
                launch: launch.clone(),
            })
            .collect())
    }

    pub fn proves(
        &self,
        source: &chat::Session,
        current: &chat::Session,
        serving: &HostSessionProof,
    ) -> bool {
        if !serving.is_complete()
            || current.proof.as_ref() != Some(serving)
            || !source
                .proof
                .as_ref()
                .is_some_and(HostSessionProof::is_complete)
        {
            return false;
        }
        #[cfg(all(target_os = "macos", feature = "host"))]
        if self.observations.iter().any(|observation| {
            observation.replacement == *current
                && observation
                    .issued()
                    .any(|(issued, launch)| same_issued_source(issued, launch, source))
        }) {
            return true;
        }
        self.entries.get(&current.id).is_some_and(|saved| {
            // Live resolution can authenticate a later actor. The read-only
            // verifier needs the exact durably issued replacement.
            saved.entry.replacement == *current && saved.proves(self.root.as_ref(), source)
        })
    }

    #[cfg(test)]
    pub(crate) fn retired_count(&self) -> usize {
        self.retired.len()
    }

    /// True when `serving` itself closed the chat `source` describes, on
    /// purpose, after it was issued as that chat's exact replacement. A chat
    /// that is merely absent, or was closed by an earlier daemon, is not.
    ///
    /// Only the sources the recovered entry held itself count, not those
    /// archived from earlier updates: an update's census names the chat as
    /// the daemon it replaced served it, which the entry keeps.
    pub fn proves_retired(&self, source: &chat::Session, serving: &HostSessionProof) -> bool {
        self.retired_from(source, serving).is_some()
    }

    /// [`Self::proves_retired`] for a chat still listed by a read taken just
    /// before its daemon closed it: exactly the replacement it recorded.
    pub fn proves_retired_listed(
        &self,
        source: &chat::Session,
        current: &chat::Session,
        serving: &HostSessionProof,
    ) -> bool {
        self.retired_from(source, serving)
            .is_some_and(|entry| entry.replacement == *current)
    }

    fn retired_from(
        &self,
        source: &chat::Session,
        serving: &HostSessionProof,
    ) -> Option<&RecoveredChat> {
        if !serving.is_complete()
            || !source
                .proof
                .as_ref()
                .is_some_and(HostSessionProof::is_complete)
        {
            return None;
        }
        self.retired
            .iter()
            .find(|RetiredChat { reason, entry }| {
                // A new reason must decide whether it accounts for a chat.
                let deliberate = match reason {
                    CloseReason::LegacyPermissionReviewer
                    | CloseReason::AutomationRelease
                    | CloseReason::IdleProvider
                    | CloseReason::CapacityLimit => true,
                };
                deliberate
                    && entry.replacement.id == source.id
                    && entry.replacement.proof.as_ref() == Some(serving)
                    && entry
                        .issued()
                        .any(|(issued, launch)| same_issued_source(issued, launch, source))
            })
            .map(|retired| &retired.entry)
    }
}

#[cfg(any(feature = "host", test))]
struct ArchiveWrite {
    stamp: ArchiveStamp,
    shards: Vec<(String, Vec<u8>)>,
}

#[cfg(any(feature = "host", test))]
enum BindingsUpdate {
    Unchanged,
    Write(Vec<u8>),
    Remove,
}

#[cfg(any(feature = "host", test))]
struct RecoveredPublication {
    head: Vec<u8>,
    bindings: BindingsUpdate,
    archive: Vec<ArchiveWrite>,
    current_proofs: Vec<HostSessionProof>,
    source_proofs: Vec<HostSessionProof>,
}

impl Store {
    pub(super) fn read_recovered(
        &self,
    ) -> Result<BTreeMap<crate::model::TerminalId, StoredChat>, String> {
        let Some(bytes) = self.read_named(RECOVERED_FILE)? else {
            return Ok(BTreeMap::new());
        };
        let report: UnattachedReport<Vec<StoredChat>> =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if report.version != 1 || report.conversations.len() > MAX_CHATS {
            return Err("Unsupported recovered conversation evidence; it was preserved".into());
        }
        let bindings = if report
            .conversations
            .iter()
            .any(|saved| saved.archive.is_none())
        {
            self.read_bindings()?
        } else {
            Vec::new()
        };
        let mut entries = BTreeMap::new();
        for mut saved in report.conversations {
            if saved.archive.is_none() {
                saved.archive = bindings
                    .iter()
                    .rev()
                    .find(|binding| {
                        binding.replacement.id == saved.entry.replacement.id
                            && binding.matches(&saved.entry)
                    })
                    .map(|binding| binding.stamp);
            }
            if entries.insert(saved.entry.replacement.id, saved).is_some() {
                return Err(
                    "Recovered conversation evidence has duplicate replacements; it was preserved"
                        .into(),
                );
            }
        }
        Ok(entries)
    }

    fn read_retired(&self) -> Result<Vec<RetiredChat>, String> {
        let Some(bytes) = self.read_named(RETIRED_FILE)? else {
            return Ok(Vec::new());
        };
        let report: RetiredReport =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if report.version != RETIRED_VERSION || report.retired.len() > MAX_CHATS {
            return Err("Unsupported deliberately closed conversation evidence".into());
        }
        Ok(report.retired)
    }

    /// Records, before the daemon `serving` closes the recovered chat `id`
    /// itself, that it does so on purpose, keeping the exact lineage its
    /// recovered entry holds. Closing then forgets that entry as usual. False
    /// when no update handed the chat to `serving`, so none can expect it.
    ///
    /// Only `serving`'s retirements are kept: a verifier accepts one only
    /// from the daemon serving it.
    #[cfg(any(feature = "host", test))]
    pub fn record_retired(
        &self,
        id: crate::model::TerminalId,
        serving: &HostSessionProof,
        reason: CloseReason,
    ) -> Result<bool, String> {
        let _update = RECOVERED_WRITE.lock().unwrap_or_else(|p| p.into_inner());
        // A head nobody can read proves no chat, recorded or not.
        let mut head = match self.read_recovered() {
            Ok(head) => head,
            Err(error) => {
                tracing::warn!(%error, "recovered conversation evidence is unreadable");
                return Ok(false);
            }
        };
        let Some(saved) = head
            .remove(&id)
            .filter(|saved| saved.entry.replacement.proof.as_ref() == Some(serving))
        else {
            return Ok(false);
        };
        let mut retired = self.read_retired().unwrap_or_else(|error| {
            tracing::warn!(%error, "replacing unreadable deliberately closed conversation evidence");
            Vec::new()
        });
        retired.retain(|kept| {
            kept.entry.replacement.id != id
                && kept.entry.replacement.proof.as_ref() == Some(serving)
        });
        if retired.len() >= MAX_CHATS {
            return Err("Too many deliberately closed conversations to record".into());
        }
        retired.push(RetiredChat {
            reason,
            entry: saved.entry,
        });
        self.write_retired(retired)?;
        Ok(true)
    }

    /// Withdraws the record [`Self::record_retired`] made for `id`, when the
    /// chat could not be closed after all.
    #[cfg(any(feature = "host", test))]
    pub fn forget_retired(&self, id: crate::model::TerminalId) -> Result<(), String> {
        let _update = RECOVERED_WRITE.lock().unwrap_or_else(|p| p.into_inner());
        let mut retired = self.read_retired()?;
        let before = retired.len();
        retired.retain(|kept| kept.entry.replacement.id != id);
        if retired.len() == before {
            return Ok(());
        }
        self.write_retired(retired)
    }

    #[cfg(any(feature = "host", test))]
    fn write_retired(&self, retired: Vec<RetiredChat>) -> Result<(), String> {
        let bytes = encode_bounded(
            &RetiredReport {
                version: RETIRED_VERSION,
                retired,
            },
            "Deliberately closed conversations exceed their 8 MiB byte limit",
        )?;
        self.write_named(RETIRED_FILE, &bytes)
    }

    fn read_bindings(&self) -> Result<Vec<ArchiveBinding>, String> {
        let Some(bytes) = self.read_named(BINDINGS_FILE)? else {
            return Ok(Vec::new());
        };
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())
    }

    /// Read the current replacements for a fenced daemon inventory. A historical
    /// query then opens at most one proof shard, irrespective of update count.
    pub fn recovered_chats(&self) -> Result<RecoveredChats, String> {
        Ok(RecoveredChats {
            entries: self.read_recovered()?,
            // Unreadable retirements prove nothing; a chat that needed one is
            // then reported missing, never accounted for.
            retired: self.read_retired().unwrap_or_else(|error| {
                tracing::warn!(%error, "deliberately closed conversation evidence is unreadable");
                Vec::new()
            }),
            root: Some(self.root.try_clone().map_err(|error| error.to_string())?),
            #[cfg(all(target_os = "macos", feature = "host"))]
            observations: Vec::new(),
        })
    }

    #[cfg(any(feature = "host", test))]
    pub fn record_recovered(&self, entries: &[RecoveredChat]) -> Result<(), String> {
        let _update = RECOVERED_WRITE.lock().unwrap_or_else(|p| p.into_inner());
        let publication = self.plan_recovered(entries)?;
        for write in publication.archive {
            let directory = fs_safety::create_directory_beneath(
                &self.root,
                Path::new(&archive_directory(write.stamp.lineage)),
                0o700,
            )
            .map_err(|error| error.to_string())?;
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())?;
            let archive = Store::from_root(directory.into_directory());
            for (name, bytes) in write.shards {
                archive.write_named(&name, &bytes)?;
            }
        }
        if let BindingsUpdate::Write(bindings) = &publication.bindings {
            self.write_named(BINDINGS_FILE, bindings)?;
        }
        self.write_named(RECOVERED_FILE, &publication.head)?;
        if matches!(publication.bindings, BindingsUpdate::Remove) {
            self.unlink_optional(BINDINGS_FILE)?;
        }
        if !publication.current_proofs.is_empty()
            && let Err(error) = self
                .prune_retired_for_proofs(&publication.current_proofs, &publication.source_proofs)
        {
            tracing::warn!(%error, "could not prune superseded retired conversation evidence");
        }
        Ok(())
    }

    #[cfg(any(feature = "host", test))]
    fn unlink_optional(&self, name: &str) -> Result<(), String> {
        match fs_safety::unlink_within(&self.root, OsStr::new(name)) {
            Ok(()) => fs_safety::sync_directory(&self.root).map_err(|error| error.to_string()),
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    #[cfg(any(feature = "host", test))]
    fn unattached_chat_ids(&self) -> Option<std::collections::BTreeSet<crate::model::TerminalId>> {
        match self.read_unattached::<UnattachedChat>() {
            Ok(Some(entries)) => Some(entries.into_iter().map(|entry| entry.summary.id).collect()),
            Ok(None) => Some(std::collections::BTreeSet::new()),
            Err(error) => {
                tracing::warn!(%error, "unattached conversation evidence is unreadable; skipping stale recovery pruning");
                None
            }
        }
    }

    #[cfg(any(feature = "host", test))]
    fn prune_retired_for_proofs(
        &self,
        current_proofs: &[HostSessionProof],
        source_proofs: &[HostSessionProof],
    ) -> Result<(), String> {
        let mut retired = match self.read_retired() {
            Ok(retired) => retired,
            Err(error) => {
                tracing::warn!(%error, "deliberately closed conversation evidence is unreadable; skipping pruning");
                return Ok(());
            }
        };
        let before = retired.len();
        retired.retain(|kept| {
            let Some(proof) = kept
                .entry
                .replacement
                .proof
                .as_ref()
                .filter(|proof| proof.is_complete())
            else {
                return false;
            };
            let same_boot = current_proofs
                .iter()
                .any(|current| current.boot_id == proof.boot_id);
            same_boot && (current_proofs.contains(proof) || source_proofs.contains(proof))
        });
        if retired.len() == before {
            return Ok(());
        }
        if retired.is_empty() {
            self.unlink_optional(RETIRED_FILE)
        } else {
            self.write_retired(retired)
        }
    }

    #[cfg(feature = "host")]
    pub fn preflight_recovered(&self, chats: &mut [Chat]) -> Result<(), String> {
        let _update = RECOVERED_WRITE.lock().unwrap_or_else(|p| p.into_inner());
        let head = self.read_recovered()?;
        self.compact_checkpoint_sources(chats, &head)?;
        let entries = chats
            .iter()
            .map(|chat| {
                Ok(RecoveredChat {
                    evidence: chat.clone(),
                    replacement: restored_chat(&chat.source, &chat.launch)?,
                    aliases: Vec::new(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let publication = self.plan_recovered_with_head(&entries, head)?;
        // Check storage before stopping source owners. No preflight data
        // becomes visible as replay or lookup evidence.
        let (mut file, temporary) =
            fs_safety::create_temporary_in(&self.root, 0o600).map_err(|error| error.to_string())?;
        let result = (|| {
            file.write_all(&publication.head)?;
            if let BindingsUpdate::Write(bindings) = &publication.bindings {
                file.write_all(bindings)?;
            }
            for write in &publication.archive {
                for (_, bytes) in &write.shards {
                    file.write_all(bytes)?;
                }
            }
            file.sync_all()
        })()
        .map_err(|error| error.to_string());
        let removed = fs_safety::unlink_within(&self.root, &temporary)
            .map_err(|error| error.to_string())
            .and_then(|()| {
                fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())
            });
        result.and(removed)
    }

    #[cfg(any(feature = "host", test))]
    fn compact_checkpoint_sources(
        &self,
        chats: &mut [Chat],
        head: &BTreeMap<crate::model::TerminalId, StoredChat>,
    ) -> Result<(), String> {
        for chat in chats {
            if chat.previous_sources.is_empty() {
                continue;
            }
            let Some(saved) = head
                .get(&chat.source.id)
                .filter(|saved| same_recovery_launch(&chat.launch, &saved.entry.evidence.launch))
            else {
                continue;
            };
            // Retained lineage consists of independent holder-issued aliases.
            // A restarted chat instead validates an ordered chain, so elide
            // only its proven prefix and retain any unrecorded edge.
            let retained = chat.source.native_continuity.retains_provider();
            let bridge = if follows_published_chat(chat, &saved.entry.replacement) {
                None
            } else if retained {
                let Some(bridge) = chat.previous_sources.iter().position(|previous| {
                    previous.source == saved.entry.replacement && previous.launch == chat.launch
                }) else {
                    continue;
                };
                // A retained holder can issue a changed presentation under
                // one proof. Keep its exact prior publication as the edge
                // that binds the next recovered head to this archive.
                Some(bridge)
            } else {
                continue;
            };
            let mut sources = Vec::new();
            let mut recorded = 0;
            for (index, previous) in chat.previous_sources.iter().enumerate() {
                let exact = |(source, launch): (&chat::Session, &chat::Launch)| {
                    *source == previous.source && *launch == previous.launch
                };
                let proved = saved.entry.issued().any(exact)
                    || saved
                        .archived_sources(Some(&self.root), &previous.source)?
                        .iter()
                        .any(exact);
                if retained {
                    if !proved || bridge == Some(index) {
                        sources.push(previous.clone());
                    }
                } else if !proved {
                    break;
                } else {
                    recorded += 1;
                }
            }
            if retained {
                chat.previous_sources = sources;
            } else {
                chat.previous_sources.drain(..recorded);
            }
        }
        Ok(())
    }

    #[cfg(any(feature = "host", test))]
    fn plan_recovered(&self, entries: &[RecoveredChat]) -> Result<RecoveredPublication, String> {
        self.plan_recovered_with_head(entries, self.read_recovered()?)
    }

    #[cfg(any(feature = "host", test))]
    fn plan_recovered_with_head(
        &self,
        entries: &[RecoveredChat],
        mut head: BTreeMap<crate::model::TerminalId, StoredChat>,
    ) -> Result<RecoveredPublication, String> {
        let mut current_proofs = Vec::new();
        let mut source_proofs = Vec::new();
        let mut incoming_ids = std::collections::BTreeSet::new();
        for entry in entries {
            incoming_ids.insert(entry.replacement.id);
            if let Some(proof) = entry
                .replacement
                .proof
                .as_ref()
                .filter(|proof| proof.is_complete())
                && !current_proofs.contains(proof)
            {
                current_proofs.push(proof.clone());
            }
            if let Some(proof) = entry
                .evidence
                .source
                .proof
                .as_ref()
                .filter(|proof| proof.is_complete())
                && !source_proofs.contains(proof)
            {
                source_proofs.push(proof.clone());
            }
        }
        // Prune entries belonging to superseded daemon proofs (from prior
        // boots or 2+ incarnations ago) that are neither part of this update
        // nor referenced by unattached conversation evidence. Immediate
        // predecessor proofs remain intact for unattached lookup, incremental
        // writes, and immediate rollback.
        let mut pruned_head = false;
        if !current_proofs.is_empty()
            && let Some(unattached_ids) = self.unattached_chat_ids()
        {
            let before = head.len();
            head.retain(|id, saved| {
                if incoming_ids.contains(id) || unattached_ids.contains(id) {
                    return true;
                }
                let Some(proof) = saved
                    .entry
                    .replacement
                    .proof
                    .as_ref()
                    .filter(|proof| proof.is_complete())
                else {
                    return false;
                };
                let same_boot = current_proofs
                    .iter()
                    .any(|current| current.boot_id == proof.boot_id);
                if !same_boot {
                    return false;
                }
                #[cfg(target_os = "macos")]
                if saved.entry.replacement.launch.provider == crate::agent::Provider::Codex
                    && saved.entry.replacement.native_continuity
                        == chat::NativeContinuity::ReconnectOnly
                    && saved.entry.replacement.owns_codex_listener()
                    && saved.entry.replacement.terminal.is_none()
                {
                    return true;
                }
                current_proofs.contains(proof) || source_proofs.contains(proof)
            });
            pruned_head = head.len() != before;
        }
        let mut archive = Vec::new();
        let mut bindings = head
            .values()
            .filter_map(ArchiveBinding::for_chat)
            .collect::<Vec<_>>();
        let mut changed_bindings = pruned_head;
        for entry in entries {
            validate_chat_source(&entry.evidence.source, &entry.evidence.launch)?;
            if entry.replacement.id != entry.evidence.source.id
                || entry.replacement.launch.provider != entry.evidence.launch.provider
                || entry.replacement.launch.session_id != entry.evidence.launch.session_id
                || entry.replacement.owned_codex_listener
                    != entry.evidence.source.owned_codex_listener
                || (entry.replacement.launch.recipe != entry.evidence.source.launch.recipe
                    && !chat::is_upgrade_recovery(&entry.evidence.source, &entry.replacement))
            {
                return Err("Recovered conversation evidence changed its exact identity".into());
            }
            let mut entry = entry.clone();
            if entry
                .evidence
                .restrict_recovery_lineage_to_confirmed_thread()
            {
                // A running actor can confirm a different thread while its
                // issued descriptor stays frozen. The checkpoint still needs
                // that exact source, but its recovered head and preflight must
                // both plan publication for the confirmed thread.
                entry
                    .aliases
                    .retain(|alias| alias.launch.session_id == entry.evidence.launch.session_id);
            }
            entry.aliases.retain(|alias| {
                *alias != entry.evidence.source
                    && *alias != entry.replacement
                    && !entry.evidence.previous_sources.iter().any(|previous| {
                        previous.source == *alias && previous.launch == entry.evidence.launch
                    })
            });
            let id = entry.replacement.id;
            let mut stamp = None;
            if let Some(old) = head.get(&id) {
                if old.entry == entry {
                    continue;
                }
                // Follow an issued edge. A matching pane ID alone cannot reuse
                // an archive from an unrelated provider or relaunch.
                let retries_same_checkpoint = old.entry.evidence.source == entry.evidence.source
                    && old.entry.evidence.launch == entry.evidence.launch;
                let follows = retries_same_checkpoint || entry.follows(&old.entry.replacement);
                if follows && !entry.continues_launch(&old.entry) {
                    return Err(
                        "Recovered conversation lineage changed its effective launch".into(),
                    );
                }
                if follows {
                    let next = match old.archive {
                        Some(previous) => ArchiveStamp {
                            lineage: previous.lineage,
                            revision: previous
                                .revision
                                .checked_add(1)
                                .ok_or("Recovered conversation revision exhausted")?,
                        },
                        None => {
                            use sha2::{Digest, Sha256};
                            // A retry of the same published predecessor writes
                            // the same archive, even if the first publication
                            // stopped between a shard and the recovered head.
                            let old_bytes = serde_json::to_vec(&old.entry)
                                .map_err(|error| error.to_string())?;
                            let digest = Sha256::digest(old_bytes);
                            ArchiveStamp {
                                lineage: uuid::Uuid::from_slice(&digest[..16])
                                    .map_err(|error| error.to_string())?,
                                revision: 1,
                            }
                        }
                    };
                    // Only previously published sources go into a reused
                    // lineage. A partial write cannot introduce authority on
                    // retry, even if the attempted replacement changes.
                    let sources = old.entry.issued_sources().collect::<Vec<_>>();
                    let write = self.plan_archive(id, old.archive, next, &sources)?;
                    if !write.shards.is_empty() {
                        archive.push(write);
                    }
                    entry
                        .evidence
                        .previous_sources
                        .retain(|source| !sources.contains(source));
                    stamp = Some(next);
                }
            }
            let saved = StoredChat {
                entry,
                archive: stamp,
            };
            if let Some(binding) = ArchiveBinding::for_chat(&saved) {
                changed_bindings = true;
                bindings.push(binding);
            }
            head.insert(id, saved);
        }
        Ok(RecoveredPublication {
            head: self.encode_recovered(&head)?,
            bindings: if changed_bindings {
                if bindings.is_empty() {
                    BindingsUpdate::Remove
                } else {
                    BindingsUpdate::Write(encode_bounded(
                        &bindings,
                        "Recovered conversation bindings exceed their 8 MiB byte limit",
                    )?)
                }
            } else {
                BindingsUpdate::Unchanged
            },
            archive,
            current_proofs,
            source_proofs,
        })
    }

    #[cfg(any(feature = "host", test))]
    fn plan_archive(
        &self,
        id: crate::model::TerminalId,
        previous: Option<ArchiveStamp>,
        stamp: ArchiveStamp,
        sources: &[ChatSource],
    ) -> Result<ArchiveWrite, String> {
        let existing = previous
            .map(|previous| {
                let archive = archive_store(&self.root, previous.lineage)?
                    .ok_or("Published recovered conversation archive is missing")?;
                if archive
                    .root
                    .metadata()
                    .map_err(|error| error.to_string())?
                    .mode()
                    & 0o300
                    != 0o300
                {
                    return Err("Recovered conversation archive is not writable".into());
                }
                Ok::<_, String>(archive)
            })
            .transpose()?;
        let mut grouped = BTreeMap::new();
        for source in sources {
            if source.source.id != id {
                return Err(
                    "Recovered conversation archive source has a different session ID".into(),
                );
            }
            if let Some(proof) = source
                .source
                .proof
                .as_ref()
                .filter(|proof| proof.is_complete())
            {
                grouped
                    .entry(proof_file(proof)?)
                    .or_insert_with(|| (proof, Vec::new()))
                    .1
                    .push(source);
            }
        }
        let mut shards = Vec::new();
        for (name, (proof, group)) in grouped {
            let mut archived = existing.as_ref().map_or_else(
                || Ok(ProofShard::default()),
                |archive| read_shard(archive, &name, id, proof),
            )?;
            let old_len = archived.sources.len();
            for source in group {
                archived.insert(stamp.revision, source);
            }
            if archived.sources.len() != old_len {
                let bytes = encode_bounded(
                    &archived,
                    "Recovered source proof exceeds its 8 MiB byte limit",
                )?;
                shards.push((name, bytes));
            }
        }
        Ok(ArchiveWrite { stamp, shards })
    }

    #[cfg(any(feature = "host", test))]
    fn encode_recovered(
        &self,
        head: &BTreeMap<crate::model::TerminalId, StoredChat>,
    ) -> Result<Vec<u8>, String> {
        if head.len() > MAX_CHATS {
            return Err("Unconfirmed pane recovery evidence reached its capacity; existing evidence was preserved".into());
        }
        encode_bounded(
            &UnattachedReport {
                version: 1,
                conversations: head.values().collect::<Vec<_>>(),
            },
            "Unconfirmed pane recovery evidence exceeds its 8 MiB byte limit; existing evidence was preserved",
        )
    }

    #[cfg(feature = "host")]
    pub fn recovered_sources(
        &self,
        source: &chat::Session,
        replacement: &chat::Session,
    ) -> Result<Option<Vec<ChatSource>>, String> {
        self.recovered_chats()?
            .sources_for_live(source, replacement)
    }

    /// Cleanup requires an exact former descriptor of the exact published
    /// replacement. Live attachment may also accept a learned identity.
    #[cfg(feature = "host")]
    pub fn proves_exact_recovered_source(
        &self,
        source: &chat::Session,
        replacement: &chat::Session,
    ) -> Result<bool, String> {
        if !source
            .proof
            .as_ref()
            .is_some_and(HostSessionProof::is_complete)
            || !replacement
                .proof
                .as_ref()
                .is_some_and(HostSessionProof::is_complete)
        {
            return Ok(false);
        }
        let recovered = self.recovered_chats()?;
        Ok(recovered.entries.get(&replacement.id).is_some_and(|saved| {
            saved.entry.replacement == *replacement
                && saved.has_source(recovered.root.as_ref(), source, |issued, _| {
                    issued == source
                })
        }))
    }

    #[cfg(any(feature = "host", test))]
    pub fn retire_recovered(&self, id: crate::model::TerminalId) -> Result<(), String> {
        let _update = RECOVERED_WRITE.lock().unwrap_or_else(|p| p.into_inner());
        let mut head = self.read_recovered()?;
        let Some(retired) = head.remove(&id) else {
            return Ok(());
        };
        if head.is_empty() {
            fs_safety::unlink_within(&self.root, OsStr::new(RECOVERED_FILE))
                .map_err(|error| error.to_string())?;
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())?;
        } else {
            self.write_named(RECOVERED_FILE, &self.encode_recovered(&head)?)?;
        }
        if retired.archive.is_some() {
            let mut bindings = self.read_bindings()?;
            let before = bindings.len();
            bindings.retain(|binding| binding.replacement.id != id);
            if bindings.len() != before {
                if bindings.is_empty() {
                    fs_safety::unlink_within(&self.root, OsStr::new(BINDINGS_FILE))
                        .map_err(|error| error.to_string())?;
                    fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())?;
                } else {
                    let bytes = encode_bounded(
                        &bindings,
                        "Recovered conversation bindings exceed their 8 MiB byte limit",
                    )?;
                    self.write_named(BINDINGS_FILE, &bytes)?;
                }
            }
        }
        if let Some(stamp) = retired.archive {
            self.remove_recovered_archive(stamp.lineage)?;
        }
        Ok(())
    }

    /// The private archive directories are themselves the durable cleanup
    /// candidates. Current v1 heads can name them through the bindings file.
    #[cfg(any(feature = "host", test))]
    pub fn collect_recovered_archives(&self) -> Result<(), String> {
        let _update = RECOVERED_WRITE.lock().unwrap_or_else(|p| p.into_inner());
        let head = self.read_recovered()?;
        let live: std::collections::BTreeSet<_> = head
            .values()
            .filter_map(|saved| saved.archive.map(|stamp| stamp.lineage))
            .collect();
        let mut obsolete = Vec::new();
        fs_safety::any_entry_within(&self.root, |name| {
            if let Some(name) = name.to_str()
                && let Some(suffix) = name.strip_prefix(ARCHIVE_PREFIX)
                && let Ok(lineage) = uuid::Uuid::parse_str(suffix)
                && name == archive_directory(lineage)
                && !live.contains(&lineage)
            {
                obsolete.push(lineage);
            }
            false
        })
        .map_err(|error| error.to_string())?;
        let mut failed = None;
        if !obsolete.is_empty() {
            // A writer may have renamed the head but failed its directory sync.
            // Make the observed head durable before reclaiming any of its history.
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())?;
            for lineage in obsolete {
                if let Err(error) = self.remove_recovered_archive(lineage) {
                    failed.get_or_insert(error);
                }
            }
        }
        let mut bindings = self.read_bindings()?;
        let before = bindings.len();
        bindings.retain(|binding| live.contains(&binding.stamp.lineage));
        if bindings.len() != before {
            let result = if bindings.is_empty() {
                self.unlink_optional(BINDINGS_FILE)
            } else {
                encode_bounded(
                    &bindings,
                    "Recovered conversation bindings exceed their 8 MiB byte limit",
                )
                .and_then(|bytes| self.write_named(BINDINGS_FILE, &bytes))
            };
            if let Err(error) = result {
                failed.get_or_insert(error);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    #[cfg(any(feature = "host", test))]
    fn remove_recovered_archive(&self, lineage: uuid::Uuid) -> Result<(), String> {
        let Some(archive) = archive_store(&self.root, lineage)? else {
            return Ok(());
        };
        loop {
            let (names, more) = fs_safety::first_entries_within(&archive.root, 256)
                .map_err(|error| error.to_string())?;
            for name in names {
                fs_safety::unlink_within(&archive.root, &name)
                    .map_err(|error| error.to_string())?;
            }
            if !more {
                break;
            }
        }
        fs_safety::remove_directory_within(&self.root, OsStr::new(&archive_directory(lineage)))
            .map_err(|error| error.to_string())?;
        fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::super::timeout_tests::recovered_fixture;
    use super::*;

    #[test]
    fn fixed_chat_roster_keeps_handoffs_bounded_and_proves_the_oldest_pane() {
        use crate::agent::Provider;

        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let legacy_store = Store::open(&directory.path().join("inline-history")).unwrap();
        let mut roster = (0..150)
            .map(|index| {
                let provider = if index % 2 == 0 {
                    Provider::Claude
                } else {
                    Provider::Codex
                };
                let mut chat = recovered_fixture(provider).evidence;
                chat.source
                    .launch
                    .recipe
                    .environment
                    .insert("SYNTHETIC_ENVIRONMENT".into(), "x".repeat(4096));
                chat.launch = chat.source.launch.clone();
                if provider == Provider::Claude {
                    chat.source.native_continuity =
                        chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
                } else {
                    chat.source.terminal = Some(Box::new(
                        crate::terminal_ipc::TerminalDescriptor::relaunchable(
                            chat.source.id,
                            chat.launch.recipe.clone(),
                            None,
                        )
                        .session,
                    ));
                }
                chat
            })
            .collect::<Vec<_>>();
        let oldest = roster
            .iter()
            .map(|chat| chat.source.clone())
            .collect::<Vec<_>>();
        let mut legacy = roster.clone();
        let mut first_legacy_refusal = None;
        let mut last_legacy_bytes = 0;
        let mut legacy_journal_refusal = None;
        let mut last_legacy_journal_bytes = 0;
        let mut bytes = Vec::new();
        for generation in 1..=12 {
            let source_proof = roster[0].source.proof.clone().unwrap();
            store
                .compact_checkpoint_sources(&mut roster, &store.read_recovered().unwrap())
                .unwrap();
            assert!(roster.iter().all(|chat| chat.previous_sources.is_empty()));
            let checkpoint = Checkpoint::new(source_proof.clone(), vec![], vec![], roster.clone());

            if first_legacy_refusal.is_none() {
                let legacy_checkpoint =
                    Checkpoint::new(source_proof, vec![], vec![], legacy.clone());
                match encode_checkpoint(&legacy_checkpoint) {
                    Ok(previous) => last_legacy_bytes = previous.len(),
                    Err(error) => {
                        assert!(error.contains("8 MiB"), "{error}");
                        first_legacy_refusal = Some(generation);
                    }
                }
            }
            store.save(&checkpoint).unwrap();
            let entries = roster
                .iter()
                .map(|chat| {
                    let mut replacement = chat.source.clone();
                    replacement.proof.as_mut().unwrap().host_incarnation =
                        format!("generation-{generation:02}").into();
                    RecoveredChat {
                        evidence: chat.clone(),
                        replacement,
                        aliases: vec![],
                    }
                })
                .collect::<Vec<_>>();
            if legacy_journal_refusal.is_none() {
                let inline = legacy
                    .iter()
                    .zip(&entries)
                    .map(|(legacy, entry)| RecoveredChat {
                        evidence: legacy.clone(),
                        replacement: entry.replacement.clone(),
                        aliases: Vec::new(),
                    })
                    .collect::<Vec<_>>();
                match legacy_store.record_recovered(&inline) {
                    Ok(()) => {
                        last_legacy_journal_bytes =
                            std::fs::metadata(legacy_store.path.with_file_name(RECOVERED_FILE))
                                .unwrap()
                                .len()
                    }
                    Err(error) => {
                        assert!(error.contains("8 MiB"), "{error}");
                        legacy_journal_refusal = Some(generation);
                    }
                }
            }
            store.record_recovered(&entries).unwrap();
            bytes.push((
                std::fs::metadata(&store.path).unwrap().len(),
                std::fs::metadata(directory.path().join(RECOVERED_FILE))
                    .unwrap()
                    .len(),
            ));
            if generation == 12 {
                let binding_bytes = std::fs::metadata(directory.path().join(BINDINGS_FILE))
                    .unwrap()
                    .len();
                eprintln!("Generation 12 archive bindings: {binding_bytes} bytes");
            }
            let recovered = store.recovered_chats().unwrap();
            // Exercise the complete roster at the final generation and retain
            // an exact oldest-pane check at each intermediate generation.
            let count = if generation == 12 { entries.len() } else { 2 };
            for (oldest, entry) in oldest.iter().zip(&entries).take(count) {
                let current = &entry.replacement;
                let serving = current.proof.as_ref().unwrap();
                assert!(recovered.proves(oldest, current, serving));
                let mut forged = oldest.clone();
                forged
                    .launch
                    .recipe
                    .environment
                    .insert("ACCOUNT".into(), "different".into());
                assert!(!recovered.proves(&forged, current, serving));
            }
            #[cfg(feature = "host")]
            for (original, entry) in oldest.iter().zip(&entries).take(2) {
                let current = &entry.replacement;
                assert!(
                    store
                        .recovered_sources(original, current)
                        .unwrap()
                        .is_some()
                );
                let mut forged = original.clone();
                forged
                    .launch
                    .recipe
                    .environment
                    .insert("ACCOUNT".into(), "different".into());
                assert!(store.recovered_sources(&forged, current).unwrap().is_none());
                assert!(
                    store
                        .proves_exact_recovered_source(original, current)
                        .unwrap()
                );
                assert!(
                    !store
                        .proves_exact_recovered_source(&forged, current)
                        .unwrap()
                );
            }
            for ((chat, legacy), entry) in roster.iter_mut().zip(&mut legacy).zip(entries) {
                let source = ChatSource {
                    source: chat.source.clone(),
                    launch: chat.launch.clone(),
                };
                chat.source = entry.replacement.clone();
                if chat.source.native_continuity.retains_provider() {
                    // The authenticated holder reports previously issued aliases
                    // again, even when the previous checkpoint omitted them.
                    chat.previous_sources.clone_from(&legacy.previous_sources);
                }
                chat.previous_sources.push(source.clone());
                legacy.source = entry.replacement;
                legacy.previous_sources.push(source);
            }
        }
        let first_refusal = first_legacy_refusal.unwrap();
        assert!(first_refusal < 12);
        let final_bytes = bytes[11];
        assert_eq!(bytes[2].0, final_bytes.0);
        // The revision counter adds one JSON digit per conversation.
        assert_eq!(bytes[2].1 + 150, final_bytes.1);
        assert!(final_bytes.0 < 3 * 1024 * 1024);
        assert!(final_bytes.1 < 4 * 1024 * 1024);
        eprintln!(
            "Legacy checkpoint refusal at generation {first_refusal} after a {last_legacy_bytes}-byte checkpoint. Generation 12 checkpoint and journal: {final_bytes:?} bytes"
        );
        eprintln!(
            "Legacy journal refusal at generation {} after a {last_legacy_journal_bytes}-byte journal",
            legacy_journal_refusal.unwrap()
        );
    }

    #[test]
    fn archived_sources_are_visible_only_from_the_published_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let first = recovered_fixture(crate::agent::Provider::Claude);
        store
            .record_recovered(std::slice::from_ref(&first))
            .unwrap();
        let mut next = first.clone();
        next.evidence.source = first.replacement.clone();
        next.replacement.proof.as_mut().unwrap().host_incarnation = "next".into();
        store.record_recovered(std::slice::from_ref(&next)).unwrap();
        let earlier_head = store.recovered_chats().unwrap();

        let mut newer = next.clone();
        newer.evidence.source = next.replacement.clone();
        newer.replacement.proof.as_mut().unwrap().host_incarnation = "newer".into();
        let planned = store.plan_recovered(std::slice::from_ref(&newer)).unwrap();
        for write in &planned.archive {
            let archive = archive_store(&store.root, write.stamp.lineage)
                .unwrap()
                .unwrap();
            for (name, content) in &write.shards {
                archive.write_named(name, content).unwrap();
            }
        }
        let oldest = &first.evidence.source;
        let before_commit = store.recovered_chats().unwrap();
        assert!(before_commit.proves(
            oldest,
            &next.replacement,
            next.replacement.proof.as_ref().unwrap()
        ));
        assert!(!before_commit.proves(
            oldest,
            &newer.replacement,
            newer.replacement.proof.as_ref().unwrap()
        ));
        store
            .record_recovered(std::slice::from_ref(&newer))
            .unwrap();
        let published = store.recovered_chats().unwrap();
        assert!(published.proves(
            oldest,
            &newer.replacement,
            newer.replacement.proof.as_ref().unwrap()
        ));
        let mut last = newer.clone();
        last.evidence.source = newer.replacement.clone();
        last.replacement.proof.as_mut().unwrap().host_incarnation = "last".into();
        store.record_recovered(std::slice::from_ref(&last)).unwrap();
        assert!(!earlier_head.proves(
            &newer.replacement,
            &next.replacement,
            next.replacement.proof.as_ref().unwrap()
        ));
        let raw = store.read_named(RECOVERED_FILE).unwrap().unwrap();
        let legacy: UnattachedReport<Vec<RecoveredChat>> = serde_json::from_slice(&raw).unwrap();
        assert_eq!(legacy.version, 1);
        assert_eq!(legacy.conversations, vec![last.clone()]);

        store
            .write_named(RECOVERED_FILE, &serde_json::to_vec(&legacy).unwrap())
            .unwrap();
        store.collect_recovered_archives().unwrap();
        assert!(store.recovered_chats().unwrap().proves(
            oldest,
            &last.replacement,
            last.replacement.proof.as_ref().unwrap(),
        ));

        let mut retry = legacy.conversations.into_iter().next().unwrap();
        retry.replacement.proof.as_mut().unwrap().host_incarnation = "retry".into();
        store
            .record_recovered(std::slice::from_ref(&retry))
            .unwrap();
        assert!(store.recovered_chats().unwrap().proves(
            oldest,
            &retry.replacement,
            retry.replacement.proof.as_ref().unwrap(),
        ));

        #[cfg(feature = "host")]
        {
            let stopped = UnattachedChat::stopped(
                Chat {
                    source: retry.replacement.clone(),
                    launch: retry.evidence.launch.clone(),
                    previous_sources: Vec::new(),
                },
                "provider did not confirm the thread".into(),
            );
            store.record_unattached(&[stopped], &[]).unwrap();
            assert_eq!(
                store.stopped_reason(oldest).as_deref(),
                Some("provider did not confirm the thread")
            );
        }

        let stamp = store.read_recovered().unwrap()[&retry.replacement.id]
            .archive
            .unwrap();
        let proof_archive = directory.path().join(archive_directory(stamp.lineage));
        let mut unrelated = newer;
        let different_thread = uuid::Uuid::new_v4().to_string();
        unrelated.evidence.source.launch.session_id = Some(different_thread.clone());
        unrelated.evidence.source.launch.recipe.arguments =
            vec!["--resume".into(), different_thread];
        unrelated.evidence.launch = unrelated.evidence.source.launch.clone();
        unrelated.replacement.launch = unrelated.evidence.launch.clone();
        store
            .record_recovered(std::slice::from_ref(&unrelated))
            .unwrap();
        let published = store.recovered_chats().unwrap();
        assert!(!published.proves(
            oldest,
            &unrelated.replacement,
            unrelated.replacement.proof.as_ref().unwrap()
        ));
        assert!(proof_archive.is_dir());
        store.collect_recovered_archives().unwrap();
        assert!(!proof_archive.exists());
    }

    #[cfg(feature = "host")]
    #[test]
    fn archive_collection_retries_after_close_already_removed_the_head() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let first = recovered_fixture(crate::agent::Provider::Claude);
        store
            .record_recovered(std::slice::from_ref(&first))
            .unwrap();
        let mut second = first.clone();
        second.evidence.source = first.replacement;
        second.replacement.proof.as_mut().unwrap().host_incarnation = "second".into();
        store
            .record_recovered(std::slice::from_ref(&second))
            .unwrap();
        let id = second.replacement.id;
        let stamp = store.read_recovered().unwrap()[&id].archive.unwrap();
        let archive = directory.path().join(archive_directory(stamp.lineage));
        let blocker = archive.join("unremovable-during-close");
        fs::create_dir(&blocker).unwrap();
        assert!(store.retire_recovered(id).is_err());
        assert!(store.read_recovered().unwrap().is_empty());
        assert!(archive.is_dir());
        fs::remove_dir(blocker).unwrap();
        drop(store);

        let reopened = Store::open(directory.path()).unwrap();
        reopened.collect_recovered_archives().unwrap();
        assert!(!archive.exists());
        reopened.collect_recovered_archives().unwrap();
    }

    #[test]
    fn reconnect_only_codex_keeps_exact_older_sources_across_a_paired_view_change() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let first = recovered_fixture(crate::agent::Provider::Codex);
        store
            .record_recovered(std::slice::from_ref(&first))
            .unwrap();
        let mut second = first.clone();
        second.evidence.source = first.replacement.clone();
        second.replacement.proof.as_mut().unwrap().host_incarnation = "second".into();
        store
            .record_recovered(std::slice::from_ref(&second))
            .unwrap();

        let mut paired = second.clone();
        paired.evidence.source = second.replacement.clone();
        let terminal = crate::terminal_ipc::TerminalDescriptor::relaunchable(
            paired.evidence.source.id,
            paired.evidence.source.launch.recipe.clone(),
            None,
        )
        .session;
        paired.evidence.source.terminal = Some(Box::new(terminal.clone()));
        paired.evidence.previous_sources.push(ChatSource {
            source: first.evidence.source.clone(),
            launch: first.evidence.launch.clone(),
        });
        paired.replacement.terminal = Some(Box::new(terminal));
        paired.replacement.proof.as_mut().unwrap().host_incarnation = "paired".into();
        store
            .compact_checkpoint_sources(
                std::slice::from_mut(&mut paired.evidence),
                &store.read_recovered().unwrap(),
            )
            .unwrap();
        assert!(paired.evidence.previous_sources.is_empty());
        store
            .record_recovered(std::slice::from_ref(&paired))
            .unwrap();
        let recovered = store.recovered_chats().unwrap();
        let proof = paired.replacement.proof.as_ref().unwrap();
        assert!(recovered.proves(&first.evidence.source, &paired.replacement, proof));
        let mut forged = first.evidence.source.clone();
        forged.terminal = paired.replacement.terminal.clone();
        assert!(!recovered.proves(&forged, &paired.replacement, proof));

        let mut unpaired = paired.replacement.clone();
        unpaired.terminal = None;
        assert!(!recovered.proves(&second.evidence.source, &unpaired, proof));
        #[cfg(feature = "host")]
        assert!(
            store
                .recovered_sources(&second.evidence.source, &unpaired)
                .unwrap()
                .is_some()
        );

        let mut reset = paired.clone();
        reset.evidence.source = paired.replacement;
        reset.evidence.previous_sources.push(ChatSource {
            source: second.evidence.source,
            launch: second.evidence.launch,
        });
        let changed_thread = Some(uuid::Uuid::new_v4().to_string());
        reset.evidence.launch.session_id.clone_from(&changed_thread);
        reset.replacement.launch.session_id = changed_thread;
        reset.replacement.proof.as_mut().unwrap().host_incarnation = "reset".into();
        store
            .compact_checkpoint_sources(
                std::slice::from_mut(&mut reset.evidence),
                &store.read_recovered().unwrap(),
            )
            .unwrap();
        assert_eq!(reset.evidence.previous_sources.len(), 1);
        let before_reset = store.read_named(RECOVERED_FILE).unwrap();
        store
            .plan_recovered_with_head(
                std::slice::from_ref(&reset),
                store.read_recovered().unwrap(),
            )
            .unwrap();
        assert_eq!(store.read_named(RECOVERED_FILE).unwrap(), before_reset);

        // An earlier writer could already have saved these Ready bytes.
        store
            .record_recovered(std::slice::from_ref(&reset))
            .unwrap();
        let published_bytes = store.read_named(RECOVERED_FILE).unwrap();
        store
            .record_recovered(std::slice::from_ref(&reset))
            .unwrap();
        assert_eq!(store.read_named(RECOVERED_FILE).unwrap(), published_bytes);
        let published = store.recovered_chats().unwrap();
        let serving = reset.replacement.proof.as_ref().unwrap();
        assert!(!published.proves(&reset.evidence.source, &reset.replacement, serving));
        let mut confirmed = reset.evidence.source.clone();
        confirmed
            .launch
            .session_id
            .clone_from(&reset.evidence.launch.session_id);
        assert!(published.proves(&confirmed, &reset.replacement, serving));
        assert!(!store.recovered_chats().unwrap().proves(
            &first.evidence.source,
            &reset.replacement,
            reset.replacement.proof.as_ref().unwrap(),
        ));
    }

    #[test]
    fn retained_checkpoint_preserves_new_effective_thread_and_unpublished_aliases() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let mut first = recovered_fixture(crate::agent::Provider::Claude);
        first.evidence.source.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        first.evidence.source.launch.session_id = None;
        first.evidence.launch = first.evidence.source.launch.clone();
        first.replacement = first.evidence.source.clone();
        first.replacement.proof.as_mut().unwrap().host_incarnation = "replacement".into();
        store
            .record_recovered(std::slice::from_ref(&first))
            .unwrap();

        let mut current = first.replacement.clone();
        current.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let changed_launch = ChatSource {
            source: first.evidence.source.clone(),
            launch: current.launch.clone(),
        };
        let learned_after_publish = ChatSource {
            source: first.replacement.clone(),
            launch: current.launch.clone(),
        };
        let mut checkpoint = Chat {
            source: current.clone(),
            launch: current.launch.clone(),
            previous_sources: vec![changed_launch.clone(), learned_after_publish.clone()],
        };
        store
            .compact_checkpoint_sources(
                std::slice::from_mut(&mut checkpoint),
                &store.read_recovered().unwrap(),
            )
            .unwrap();
        // Confirmation changes the issued head. Preserve both its old alias
        // and the newly authenticated thread projection through this handoff.
        assert_eq!(
            checkpoint.previous_sources,
            vec![changed_launch, learned_after_publish]
        );
        store
            .save(&Checkpoint::new(
                current.proof.clone().unwrap(),
                vec![],
                vec![],
                vec![checkpoint.clone()],
            ))
            .unwrap();

        let mut replacement = current.clone();
        replacement.proof.as_mut().unwrap().host_incarnation = "next".into();
        store
            .record_recovered(&[RecoveredChat {
                evidence: checkpoint.clone(),
                replacement: replacement.clone(),
                aliases: Vec::new(),
            }])
            .unwrap();
        let bridge = ChatSource {
            source: replacement.clone(),
            launch: checkpoint.launch.clone(),
        };
        checkpoint.source = replacement;
        checkpoint.source.terminal = Some(Box::new(
            crate::terminal_ipc::TerminalDescriptor::relaunchable(
                checkpoint.source.id,
                checkpoint.launch.recipe.clone(),
                None,
            )
            .session,
        ));
        current.proof.as_mut().unwrap().host_incarnation = "unpublished".into();
        let unrecorded = ChatSource {
            source: current,
            launch: checkpoint.launch.clone(),
        };
        checkpoint.previous_sources.insert(1, unrecorded.clone());
        checkpoint.previous_sources.push(bridge.clone());
        store
            .compact_checkpoint_sources(
                std::slice::from_mut(&mut checkpoint),
                &store.read_recovered().unwrap(),
            )
            .unwrap();
        assert_eq!(checkpoint.previous_sources, vec![unrecorded, bridge]);
        store
            .save(&Checkpoint::new(
                checkpoint.source.proof.clone().unwrap(),
                vec![],
                vec![],
                vec![checkpoint],
            ))
            .unwrap();
    }

    #[test]
    fn record_recovered_prunes_superseded_proofs_bindings_and_retired_while_keeping_active() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();

        let make_entry = |incarnation_from: &str, incarnation_to: &str| {
            let mut entry = recovered_fixture(crate::agent::Provider::Claude);
            entry
                .evidence
                .source
                .proof
                .as_mut()
                .unwrap()
                .host_incarnation = incarnation_from.into();
            entry.replacement.proof.as_mut().unwrap().host_incarnation = incarnation_to.into();
            entry
        };
        let advance = |previous: &RecoveredChat, next_incarnation: &str| {
            let mut next = previous.clone();
            next.evidence.source = previous.replacement.clone();
            next.evidence.previous_sources.clear();
            next.aliases.clear();
            next.replacement.proof.as_mut().unwrap().host_incarnation = next_incarnation.into();
            next
        };

        // Generation 1 (p0 -> p1): active, stale, unattached_stopped, and retired_p1.
        let active_p1 = make_entry("p0", "p1");
        let stale_p1 = make_entry("p0", "p1");
        let stopped_p1 = make_entry("p0", "p1");
        let retired_p1 = make_entry("p0", "p1");
        let active_oldest = active_p1.evidence.source.clone();
        store
            .record_recovered(&[
                active_p1.clone(),
                stale_p1.clone(),
                stopped_p1.clone(),
                retired_p1.clone(),
            ])
            .unwrap();
        // Give stale_p1 and active_p1 archive lineages via a p1 -> p1b step so
        // bindings and archive directories exist for both.
        let active_p1b = advance(&active_p1, "p1b");
        let stale_p1b = advance(&stale_p1, "p1b");
        let stopped_p1b = advance(&stopped_p1, "p1b");
        let retired_p1b = advance(&retired_p1, "p1b");
        store
            .record_recovered(&[
                active_p1b.clone(),
                stale_p1b.clone(),
                stopped_p1b.clone(),
                retired_p1b.clone(),
            ])
            .unwrap();
        let stale_lineage = store.read_recovered().unwrap()[&stale_p1b.replacement.id]
            .archive
            .unwrap()
            .lineage;
        let active_lineage = store.read_recovered().unwrap()[&active_p1b.replacement.id]
            .archive
            .unwrap()
            .lineage;
        assert!(
            directory
                .path()
                .join(archive_directory(stale_lineage))
                .is_dir()
        );
        // Record a deliberate retirement under p1b and an unattached stopped chat.
        assert!(
            store
                .record_retired(
                    retired_p1b.replacement.id,
                    retired_p1b.replacement.proof.as_ref().unwrap(),
                    CloseReason::IdleProvider,
                )
                .unwrap()
        );
        store.retire_recovered(retired_p1b.replacement.id).unwrap();
        store
            .record_unattached(
                &[UnattachedChat::new(
                    Chat {
                        source: stopped_p1b.replacement.clone(),
                        launch: stopped_p1b.evidence.launch.clone(),
                        previous_sources: Vec::new(),
                    },
                    "stopped during earlier upgrade".into(),
                )],
                &[],
            )
            .unwrap();

        // Generation 2 (p1b -> p2): only active advances. Immediate predecessor
        // entries (p1b) and p1b retirements stay intact for rollback/verification.
        let active_p2 = advance(&active_p1b, "p2");
        store
            .record_recovered(std::slice::from_ref(&active_p2))
            .unwrap();
        let after_p2 = store.read_recovered().unwrap();
        assert!(after_p2.contains_key(&active_p2.replacement.id));
        assert!(after_p2.contains_key(&stale_p1b.replacement.id));
        assert!(after_p2.contains_key(&stopped_p1b.replacement.id));
        assert_eq!(store.recovered_chats().unwrap().retired_count(), 1);

        // Generation 3 (p2 -> p3): only active advances. Now p1b is superseded
        // (2 generations old): stale_p1b and retired_p1b must be pruned, while
        // active and unattached-referenced stopped_p1b remain intact.
        let active_p3 = advance(&active_p2, "p3");
        store
            .record_recovered(std::slice::from_ref(&active_p3))
            .unwrap();
        let after_p3 = store.read_recovered().unwrap();
        assert!(after_p3.contains_key(&active_p3.replacement.id));
        assert!(
            !after_p3.contains_key(&stale_p1b.replacement.id),
            "superseded p1b entry must be pruned from recovered.json"
        );
        assert!(
            after_p3.contains_key(&stopped_p1b.replacement.id),
            "entry referenced by unattached.json must stay for stopped_reason"
        );
        assert_eq!(
            store.recovered_chats().unwrap().retired_count(),
            0,
            "superseded p1b retired record must be pruned"
        );
        assert!(!directory.path().join(RETIRED_FILE).exists());
        assert!(
            store.recovered_chats().unwrap().proves(
                &active_oldest,
                &active_p3.replacement,
                active_p3.replacement.proof.as_ref().unwrap(),
            ),
            "active chat must still prove its oldest p0 source"
        );
        let bindings = store.read_bindings().unwrap();
        assert!(
            bindings
                .iter()
                .all(|binding| binding.replacement.id != stale_p1b.replacement.id),
            "pruned entry must also be removed from bindings"
        );

        // Archive collection sweeps the pruned entry's orphaned directory while
        // keeping active's archive intact.
        store.collect_recovered_archives().unwrap();
        assert!(
            !directory
                .path()
                .join(archive_directory(stale_lineage))
                .exists()
        );
        assert!(
            directory
                .path()
                .join(archive_directory(active_lineage))
                .is_dir()
        );
    }

    #[test]
    fn record_recovered_prunes_prior_boot_and_collect_cleans_orphan_bindings() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();

        let mut old_boot_1 = recovered_fixture(crate::agent::Provider::Claude);
        old_boot_1.evidence.source.proof.as_mut().unwrap().boot_id = "boot-old".into();
        old_boot_1.replacement.proof.as_mut().unwrap().boot_id = "boot-old".into();
        store
            .record_recovered(std::slice::from_ref(&old_boot_1))
            .unwrap();
        let mut old_boot_2 = old_boot_1.clone();
        old_boot_2.evidence.source = old_boot_1.replacement.clone();
        old_boot_2
            .replacement
            .proof
            .as_mut()
            .unwrap()
            .host_incarnation = "old-2".into();
        store
            .record_recovered(std::slice::from_ref(&old_boot_2))
            .unwrap();
        assert!(directory.path().join(BINDINGS_FILE).is_file());

        // New kernel boot: prior-boot entry and its bindings are pruned right away.
        let mut new_boot = recovered_fixture(crate::agent::Provider::Claude);
        new_boot.evidence.source.proof.as_mut().unwrap().boot_id = "boot-new".into();
        new_boot.replacement.proof.as_mut().unwrap().boot_id = "boot-new".into();
        store
            .record_recovered(std::slice::from_ref(&new_boot))
            .unwrap();
        let head = store.read_recovered().unwrap();
        assert_eq!(head.len(), 1);
        assert!(head.contains_key(&new_boot.replacement.id));
        assert!(
            !directory.path().join(BINDINGS_FILE).exists(),
            "empty bindings file must be removed once prior-boot entries are pruned"
        );

        // Orphan bindings left on disk are also cleaned by collect_recovered_archives.
        let orphan = vec![ArchiveBinding {
            replacement: old_boot_2.replacement,
            stamp: ArchiveStamp {
                lineage: uuid::Uuid::new_v4(),
                revision: 1,
            },
        }];
        store
            .write_named(BINDINGS_FILE, &serde_json::to_vec(&orphan).unwrap())
            .unwrap();
        store.collect_recovered_archives().unwrap();
        assert!(!directory.path().join(BINDINGS_FILE).exists());
    }

    #[test]
    fn unreadable_unattached_file_skips_pruning_to_preserve_stopped_reason_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();

        let mut old = recovered_fixture(crate::agent::Provider::Claude);
        old.evidence.source.proof.as_mut().unwrap().host_incarnation = "p0".into();
        old.replacement.proof.as_mut().unwrap().host_incarnation = "p1".into();
        store.record_recovered(std::slice::from_ref(&old)).unwrap();

        // Corrupt unattached.json so unattached_chat_ids() cannot tell which
        // IDs it references; pruning must fail safe and preserve `old`.
        store
            .write_named(UNATTACHED_FILE, b"not valid json")
            .unwrap();

        let mut newer = recovered_fixture(crate::agent::Provider::Claude);
        newer
            .evidence
            .source
            .proof
            .as_mut()
            .unwrap()
            .host_incarnation = "p2".into();
        newer.replacement.proof.as_mut().unwrap().host_incarnation = "p3".into();
        store
            .record_recovered(std::slice::from_ref(&newer))
            .unwrap();

        let head = store.read_recovered().unwrap();
        assert!(head.contains_key(&old.replacement.id));
        assert!(head.contains_key(&newer.replacement.id));
    }
}
