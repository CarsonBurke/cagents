//! A Ready daemon publishes which exact stopped source panes it retained.
//! The floor ledger alone is historical evidence, not a serving-owner proof.
use super::super::*;
use crate::terminal_ipc::TerminalDescriptor;

const FILE: &str = "daemon-upgrade.ready-outcome.json";

#[cfg(any(feature = "host", test))]
pub(in crate::upgrade::recovery) fn retained_captures(
    checkpoint: &Path,
) -> Result<impl Iterator<Item = (String, HostSessionProof)>, String> {
    let publication = read_checkpoint(&checkpoint.with_file_name(FILE))?
        .map(|bytes| {
            let publication: Publication =
                serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            if publication.version != 1
                || publication.partitions.iter().any(|partition| {
                    !valid_hash(&partition.checkpoint_hash) || !partition.source.is_complete()
                })
            {
                return Err("Unsupported Ready evidence; captures were preserved".into());
            }
            Ok::<_, String>(publication)
        })
        .transpose()?;
    Ok(publication.into_iter().flat_map(|publication| {
        publication
            .partitions
            .into_iter()
            .map(|partition| (partition.checkpoint_hash, partition.source))
    }))
}

#[derive(Serialize, Deserialize)]
struct Publication {
    version: u16,
    serving: HostSessionProof,
    target: PathBuf,
    /// Binds stopped panes to the program that serves them. Without any there
    /// is nothing to bind, a start does not read its whole program for it, and
    /// this is empty. Versions up to 0.2.19 can't read a file without it.
    #[serde(default)]
    target_hash: String,
    partitions: Vec<Partition>,
}

#[derive(Serialize, Deserialize)]
struct Partition {
    source: HostSessionProof,
    checkpoint_hash: String,
    capture_hash: String,
    chats: Vec<Session>,
    aliases: Vec<Session>,
    terminals: Vec<TerminalSession>,
}

pub(crate) struct ReadyView(Publication);

/// Captured before normal restoration consumes the exact Ready checkpoint.
#[cfg(feature = "host")]
pub struct ReadyCapture {
    checkpoint_hash: String,
    capture_hash: String,
    capture: CapturedCensus,
}

#[cfg(feature = "host")]
impl ReadyCapture {
    pub fn checkpoint_digest(&self) -> &str {
        &self.checkpoint_hash
    }

    #[cfg(any(test, target_os = "macos"))]
    pub fn covers_only_carried_work(
        &self,
        checkpoint: &crate::upgrade::handoff::Checkpoint,
    ) -> bool {
        let census = &self.capture.census;
        if !checkpoint.preserve_carried
            || checkpoint.carried.is_empty()
            || !checkpoint.terminals.is_empty()
            || !census.can_park_carried_work()
            || census.chats.len() != checkpoint.chats.len()
            || checkpoint
                .chats
                .iter()
                .any(|chat| !census.chats.contains(&chat.source))
            || census.terminals.len() != checkpoint.carried.len()
        {
            return false;
        }
        let originals = census
            .terminals
            .iter()
            .map(|source| (source.id, source))
            .collect::<std::collections::BTreeMap<_, _>>();
        originals.len() == checkpoint.carried.len()
            && checkpoint.carried.iter().all(|carried| {
                originals
                    .get(&carried.source.id)
                    .is_some_and(|source| same_terminal(source, &carried.source))
            })
    }
}

#[cfg(feature = "host")]
pub fn capture() -> Result<Option<ReadyCapture>, String> {
    let Some(store) = super::super::super::handoff::Store::existing()? else {
        return Ok(None);
    };
    capture_from(&store)
}

#[cfg(all(feature = "host", target_os = "macos"))]
pub struct ObservedCarriedReady {
    pub capture: ReadyCapture,
    pub store: crate::upgrade::handoff::Store,
    pub checkpoint: crate::upgrade::handoff::Checkpoint,
}

/// Observe precisely the approved Ready payload without repairing storage
/// permissions or transitioning the checkpoint to Restoring.
#[cfg(all(feature = "host", target_os = "macos"))]
pub fn observe_carried(expected: &str) -> Result<Option<ObservedCarriedReady>, String> {
    let store = crate::upgrade::handoff::Store::observe_existing()?
        .ok_or("Installed startup lost its acknowledged Ready checkpoint")?;
    let capture = capture_from(&store)?
        .filter(|capture| capture.checkpoint_digest() == expected)
        .ok_or("Installed startup lost its acknowledged Ready capture")?;
    let checkpoint = store
        .load_for_restore(Some(expected))?
        .ok_or("Installed startup lost its approved Ready checkpoint")?;
    if !capture.covers_only_carried_work(&checkpoint) {
        return Ok(None);
    }
    Ok(Some(ObservedCarriedReady {
        capture,
        store,
        checkpoint,
    }))
}

#[cfg(feature = "host")]
fn capture_from(store: &crate::upgrade::handoff::Store) -> Result<Option<ReadyCapture>, String> {
    let Some(status) = store.checkpoint_status()? else {
        return Ok(None);
    };
    if status.phase != super::super::super::handoff::Phase::Ready {
        return Ok(None);
    }
    let Some(bytes) = read_checkpoint(&bound_capture_path(&store.path, &status.digest))? else {
        return Ok(None);
    };
    let capture: CapturedCensus = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if capture.source != status.proof
        || capture.checkpoint_hash.as_deref() != Some(&status.digest)
        || !acknowledged(&capture)
    {
        return Err("The Ready checkpoint has no exact acknowledged original census".into());
    }
    Ok(Some(ReadyCapture {
        checkpoint_hash: status.digest,
        capture_hash: digest(&bytes),
        capture,
    }))
}

fn acknowledged(capture: &CapturedCensus) -> bool {
    matches!(
        capture.producer.as_ref(),
        Some(CaptureProducer::Acknowledged { .. })
    ) && capture
        .producer
        .as_ref()
        .is_some_and(CaptureProducer::valid)
}

fn terminal_is_listed(source: &TerminalSession, live: &[TerminalDescriptor]) -> bool {
    live.iter().any(|current| {
        current.session.id == source.id
            || current
                .upgrade_sources
                .iter()
                .any(|issued| same_terminal(source, issued))
            || current
                .upgrade_relaunches
                .iter()
                .any(|issued| same_terminal(source, &issued.source))
    })
}

fn captured_terminals(census: &Census) -> impl Iterator<Item = &TerminalSession> {
    census.terminals.iter().chain(
        census
            .chats
            .iter()
            .filter_map(|chat| chat.terminal.as_deref()),
    )
}

impl ReadyView {
    pub(crate) fn load_for_source(
        expected_source: &HostSessionProof,
        serving: &HostSessionProof,
        target: &Path,
        terminals: &[TerminalDescriptor],
        chats: &[Session],
    ) -> Result<Option<Self>, String> {
        Self::load_discovered(Some(expected_source), serving, target, terminals, chats)
    }

    fn load_discovered(
        expected_source: Option<&HostSessionProof>,
        serving: &HostSessionProof,
        target: &Path,
        terminals: &[TerminalDescriptor],
        chats: &[Session],
    ) -> Result<Option<Self>, String> {
        let Some(store) = super::super::super::handoff::Store::existing()? else {
            return Ok(None);
        };
        Self::load_at_with(
            &store.path,
            expected_source,
            serving,
            target,
            terminals,
            chats,
            super::Retention::load,
        )
    }

    #[cfg(test)]
    fn load_at(
        checkpoint: &Path,
        serving: &HostSessionProof,
        target: &Path,
        terminals: &[TerminalDescriptor],
        chats: &[Session],
        ledger: &super::super::super::floor::Ledger,
    ) -> Result<Option<Self>, String> {
        Self::load_at_with(
            checkpoint,
            None,
            serving,
            target,
            terminals,
            chats,
            |source| {
                Ok(super::Retention(
                    ledger
                        .records
                        .iter()
                        .find(|record| &record.source == source)
                        .cloned(),
                ))
            },
        )
    }

    fn load_at_with(
        checkpoint: &Path,
        expected_source: Option<&HostSessionProof>,
        serving: &HostSessionProof,
        target: &Path,
        terminals: &[TerminalDescriptor],
        chats: &[Session],
        mut read_retention: impl FnMut(&HostSessionProof) -> Result<super::Retention, String>,
    ) -> Result<Option<Self>, String> {
        let bytes = match read_checkpoint(&checkpoint.with_file_name(FILE)) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(None),
            // An unsafe/unreadable optional file has no trustworthy source
            // header. It grants no proof and cannot gate another source's own
            // verified journal. Unscoped inspection remains fully strict.
            Err(_) if expected_source.is_some() => return Ok(None),
            Err(error) => return Err(error),
        };
        let publication: Publication = if let Some(source) = expected_source {
            // Route before decoding old payloads or opening their captures.
            // Unknown data supplies no proof; a matching known header remains
            // subject to the complete current schema and ownership checks.
            let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                return Ok(None);
            };
            if value
                .get("target")
                .cloned()
                .and_then(|value| serde_json::from_value::<PathBuf>(value).ok())
                .is_some_and(|old| old != target)
            {
                return Ok(None);
            }
            let Some(partitions) = value
                .get("partitions")
                .and_then(serde_json::Value::as_array)
            else {
                return Ok(None);
            };
            let selected: Vec<_> = partitions
                .iter()
                .filter(|partition| {
                    partition
                        .get("source")
                        .cloned()
                        .and_then(|value| serde_json::from_value::<HostSessionProof>(value).ok())
                        .as_ref()
                        == Some(source)
                })
                .cloned()
                .collect();
            if selected.is_empty() {
                return Ok(None);
            }
            value["partitions"] = selected.into();
            serde_json::from_value(value).map_err(|error| error.to_string())?
        } else {
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?
        };
        if publication.version != 1
            || !serving.is_complete()
            || publication.serving != *serving
            || publication.target != target
            || (!publication.partitions.is_empty()
                && publication.target_hash != executable_hash(target)?)
        {
            return Err(
                "Stopped-pane publication does not belong to the exact serving background service"
                    .into(),
            );
        }
        let mut sources = BTreeSet::new();
        for partition in &publication.partitions {
            if !partition.source.is_complete()
                || !sources.insert(digest(
                    &serde_json::to_vec(&partition.source).map_err(|e| e.to_string())?,
                ))
            {
                return Err(
                    "Stopped-pane publication has duplicate or incomplete source ownership".into(),
                );
            }
            let bytes =
                read_checkpoint(&bound_capture_path(checkpoint, &partition.checkpoint_hash))?
                    .ok_or("The exact original stopped-pane census is unavailable")?;
            let capture: CapturedCensus =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let retained = read_retention(&partition.source)?;
            if retained.0.is_none() {
                return Err("The original stopped panes are no longer retained".into());
            }
            let chat_ids: BTreeSet<_> = partition.chats.iter().map(|chat| chat.id).collect();
            let terminal_ids: BTreeSet<_> = partition
                .terminals
                .iter()
                .map(|terminal| terminal.id)
                .collect();
            if digest(&bytes) != partition.capture_hash
                || capture.source != partition.source
                || capture.checkpoint_hash.as_deref() != Some(&partition.checkpoint_hash)
                || !acknowledged(&capture)
                || chat_ids.len() != partition.chats.len()
                || terminal_ids.len() != partition.terminals.len()
                || partition.chats.iter().any(|source| {
                    source.proof.as_ref() != Some(&partition.source)
                        || !capture.census.chats.contains(source)
                        || capture
                            .census
                            .snapshots
                            .iter()
                            .filter(|saved| saved.source == *source)
                            .count()
                            != 1
                        || !retained.chat(source)
                        || chats.iter().any(|current| current.id == source.id)
                })
                || partition.aliases.iter().any(|alias| {
                    alias.proof.as_ref() != Some(&partition.source)
                        || !chat_ids.contains(&alias.id)
                        || !capture.census.aliases.contains(alias)
                })
                || partition.terminals.iter().any(|source| {
                    source.continuity.live_proof().as_ref() != Some(&partition.source)
                        || !captured_terminals(&capture.census)
                            .any(|known| same_terminal(known, source))
                        || !retained.terminal(source)
                        || terminal_is_listed(source, terminals)
                })
            {
                return Err("Stopped-pane publication differs from its exact captured and retained originals".into());
            }
        }
        Ok(Some(Self(publication)))
    }

    pub(crate) fn paused_chat(&self, original: &Session) -> bool {
        self.0.partitions.iter().any(|partition| {
            original.proof.as_ref() == Some(&partition.source)
                && (partition.chats.contains(original) || partition.aliases.contains(original))
        })
    }

    pub(crate) fn paused_terminal(&self, original: &TerminalSession) -> bool {
        self.0.partitions.iter().any(|partition| {
            original.continuity.live_proof().as_ref() == Some(&partition.source)
                && partition
                    .terminals
                    .iter()
                    .any(|source| same_terminal(source, original))
        })
    }
}

/// Runs under the startup daemon's lease, after restoration/presentation and
/// before Ready. It records no guessed replacement or provider launch intent.
#[cfg(feature = "host")]
pub fn publish(
    ready: Option<ReadyCapture>,
    serving: &HostSessionProof,
    target: &Path,
    terminals: &[TerminalDescriptor],
    chats: &[Session],
) -> Result<(), String> {
    if !serving.is_complete() {
        return Err("Ready publication has no complete background service owner".into());
    }
    let store = super::super::super::handoff::Store::discover()?;
    let mut partitions = Vec::new();
    if let Some(ready) = ready
        && let Some(stopped) = super::super::super::floor::record_for_source(&ready.capture.source)?
    {
        let capture = ready.capture;
        let retained = super::Retention(Some(stopped.clone()));
        let paused: Vec<_> = capture
            .census
            .chats
            .iter()
            .filter(|source| {
                source.proof.as_ref() == Some(&stopped.source)
                    && retained.chat(source)
                    && !chats.iter().any(|current| current.id == source.id)
            })
            .cloned()
            .collect();
        if paused.iter().any(|source| {
            capture
                .census
                .snapshots
                .iter()
                .filter(|saved| saved.source == *source)
                .count()
                != 1
        }) {
            return Err(
                "The exact stopped chat page was not captured; Ready recovery was not claimed"
                    .into(),
            );
        }
        let ids: BTreeSet<_> = paused.iter().map(|source| source.id).collect();
        let aliases = capture
            .census
            .aliases
            .iter()
            .filter(|alias| {
                ids.contains(&alias.id) && alias.proof.as_ref() == Some(&stopped.source)
            })
            .cloned()
            .collect();
        let mut seen = BTreeSet::new();
        let paused_terminals = captured_terminals(&capture.census)
            .filter(|source| {
                source.continuity.live_proof().as_ref() == Some(&stopped.source)
                    && stopped.terminals.contains(&source.id)
                    && !terminal_is_listed(source, terminals)
                    && seen.insert(source.id)
            })
            .cloned()
            .collect::<Vec<_>>();
        if !paused.is_empty() || !paused_terminals.is_empty() {
            partitions.push(Partition {
                source: stopped.source.clone(),
                checkpoint_hash: ready.checkpoint_hash,
                capture_hash: ready.capture_hash,
                chats: paused,
                aliases,
                terminals: paused_terminals,
            });
        }
    }
    let target_hash = if partitions.is_empty() {
        String::new()
    } else {
        #[cfg(all(
            any(test, feature = "test-support"),
            feature = "host",
            target_os = "linux"
        ))]
        crate::fixture_startup::observe("Ready proof: hash executable", None);
        let hash = executable_hash(target)?;
        #[cfg(all(
            any(test, feature = "test-support"),
            feature = "host",
            target_os = "linux"
        ))]
        crate::fixture_startup::observe("Ready proof: executable hashed", None);
        hash
    };
    let publication = Publication {
        version: 1,
        serving: serving.clone(),
        target: target.to_owned(),
        target_hash,
        partitions,
    };
    let bytes = serde_json::to_vec(&publication).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > LIMIT {
        return Err("Ready stopped-pane publication exceeds its size limit".into());
    }
    // Readers in this boot need no flush, and a power cut ends every session a
    // record without stopped panes could speak of. Flushing the folder can wait
    // seconds for a whole file system, with every client waiting too.
    let outlives_boot = !publication.partitions.is_empty();
    let path = store.path.with_file_name(FILE);
    let temporary = path.with_file_name(format!(".ready-outcome-{}", uuid::Uuid::new_v4()));
    #[cfg(all(
        any(test, feature = "test-support"),
        feature = "host",
        target_os = "linux"
    ))]
    crate::fixture_startup::observe("Ready proof: publish file", None);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|e| e.to_string())?;
        file.write_all(&bytes).map_err(|e| e.to_string())?;
        if outlives_boot {
            file.sync_all().map_err(|e| e.to_string())?;
        }
        fs::rename(&temporary, &path).map_err(|e| e.to_string())?;
        if !outlives_boot {
            return Ok(());
        }
        File::open(path.parent().ok_or("Ready publication has no directory")?)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    #[cfg(all(
        any(test, feature = "test-support"),
        feature = "host",
        target_os = "linux"
    ))]
    crate::fixture_startup::observe(
        "Ready proof: publication returned",
        result.as_ref().err().map(String::as_str),
    );
    result
}

#[cfg(test)]
mod tests {
    use super::super::tests::{private_root, proof, source, write_private};
    use super::*;

    #[cfg(feature = "host")]
    #[test]
    fn parking_requires_exact_acknowledged_terminal_only_coverage() {
        use crate::{
            model::TerminalContinuity,
            upgrade::handoff::{Carried, Checkpoint},
        };
        let original = proof("terminal-owner");
        let source = TerminalSession {
            id: TerminalId::new(),
            launch: crate::model::LaunchRecipe::shell("/".into()).unwrap(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Live {
                host_session_id: original.host_session_id.clone(),
                boot_id: original.boot_id.clone(),
                host_incarnation: original.host_incarnation.clone(),
            },
        };
        let mut ready = ReadyCapture {
            checkpoint_hash: String::new(),
            capture_hash: String::new(),
            capture: CapturedCensus {
                producer: None,
                source: original.clone(),
                checkpoint_hash: None,
                census: Census {
                    terminals: vec![source.clone()],
                    ..Default::default()
                }
                .into(),
                windows: Vec::new(),
            },
        };
        let mut checkpoint = Checkpoint::new(
            original,
            Vec::new(),
            vec![Carried {
                source,
                previous_sources: Vec::new(),
                relaunches: Vec::new(),
                options: Default::default(),
            }],
            Vec::new(),
        );
        assert!(!ready.covers_only_carried_work(&checkpoint));
        checkpoint.preserve_carried = true;
        assert!(ready.covers_only_carried_work(&checkpoint));
        ready.capture.census.terminals[0].id = TerminalId::new();
        assert!(!ready.covers_only_carried_work(&checkpoint));
        ready.capture.census.terminals[0].id = checkpoint.carried[0].source.id;
        ready.capture.census.chats.push(super::super::tests::source(
            crate::agent::Provider::Claude,
            std::path::Path::new("/"),
        ));
        assert!(!ready.covers_only_carried_work(&checkpoint));
    }

    #[test]
    fn ready_paused_publication_requires_serving_owner_exact_capture_and_fresh_retention() {
        let directory = private_root();
        let checkpoint = directory.path().join("daemon-upgrade.json");
        let target = directory.path().join("cagentsd");
        write_private(&target, b"fixture; never executed");
        let original = source(crate::agent::Provider::Claude, directory.path());
        let checkpoint_hash = "b".repeat(64);
        let capture = CapturedCensus {
            producer: Some(CaptureProducer::Acknowledged {
                job: uuid::Uuid::new_v4().to_string(),
                request_hash: "a".repeat(64),
            }),
            source: proof("source"),
            checkpoint_hash: Some(checkpoint_hash.clone()),
            census: Census {
                chats: vec![original.clone()],
                snapshots: vec![super::super::super::super::floor::StoppedSnapshot {
                    source: original.clone(),
                    snapshot: Default::default(),
                    limitation: None,
                }],
                ..Default::default()
            }
            .into(),
            windows: vec![],
        };
        let bytes = serde_json::to_vec(&capture).unwrap();
        let capture_file = bound_capture_path(&checkpoint, &checkpoint_hash);
        write_private(&capture_file, &bytes);
        let mut stopped = super::super::super::super::floor::Record::new(
            proof("source"),
            vec![original.clone()],
            vec![],
        );
        stopped.snapshots = capture.census.snapshots.clone();
        let ledger = super::super::super::super::floor::Ledger {
            records: vec![stopped],
        };
        // Pruning may clear service_stopped, while the exact paused pane stays.
        assert!(!ledger.records[0].service_stopped);
        let publication = Publication {
            version: 1,
            serving: proof("successor"),
            target: target.clone(),
            target_hash: executable_hash(&target).unwrap(),
            partitions: vec![Partition {
                source: proof("source"),
                checkpoint_hash,
                capture_hash: digest(&bytes),
                chats: vec![original.clone()],
                aliases: vec![],
                terminals: vec![],
            }],
        };
        let path = checkpoint.with_file_name(FILE);
        let published = serde_json::to_vec(&publication).unwrap();
        write_private(&path, &published);
        let view = ReadyView::load_at(&checkpoint, &proof("successor"), &target, &[], &[], &ledger)
            .unwrap()
            .unwrap();
        assert!(view.paused_chat(&original));
        let mut different = original.clone();
        different.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(!view.paused_chat(&different));
        assert!(
            ReadyView::load_at(&checkpoint, &proof("foreign"), &target, &[], &[], &ledger).is_err()
        );
        assert!(
            ReadyView::load_at(
                &checkpoint,
                &proof("successor"),
                &target,
                &[],
                std::slice::from_ref(&original),
                &ledger
            )
            .is_err()
        );
        assert!(
            ReadyView::load_at(
                &checkpoint,
                &proof("successor"),
                &target,
                &[],
                &[],
                &Default::default()
            )
            .is_err()
        );
        // Stopped panes are bound to the program that serves them. Without any
        // the program's hash is empty, and a file from a version that named it
        // or left it out still reads.
        let mut unbound: Publication = serde_json::from_slice(&published).unwrap();
        unbound.target_hash.clear();
        write_private(&path, &serde_json::to_vec(&unbound).unwrap());
        assert!(
            ReadyView::load_at(&checkpoint, &proof("successor"), &target, &[], &[], &ledger)
                .is_err()
        );
        unbound.partitions.clear();
        for hash in [Some(String::new()), Some("f".repeat(64)), None] {
            let mut file = serde_json::to_value(&unbound).unwrap();
            match hash {
                Some(hash) => file["target_hash"] = hash.into(),
                None => drop(file.as_object_mut().unwrap().remove("target_hash")),
            }
            write_private(&path, &serde_json::to_vec(&file).unwrap());
            assert!(
                ReadyView::load_at(&checkpoint, &proof("successor"), &target, &[], &[], &ledger)
                    .unwrap()
                    .is_some_and(|view| !view.paused_chat(&original))
            );
        }
        // Rewriting an otherwise identical source capture into a proposed or
        // explicit record cannot qualify a normal Ready paused publication.
        for producer in [
            None,
            Some(CaptureProducer::Proposed {
                job: uuid::Uuid::new_v4().to_string(),
                request_hash: "c".repeat(64),
            }),
            Some(CaptureProducer::ExplicitCensus {
                transaction: uuid::Uuid::new_v4().to_string(),
                census_hash: "d".repeat(64),
            }),
        ] {
            let mut unqualified = capture.clone();
            unqualified.producer = producer;
            let bytes = serde_json::to_vec(&unqualified).unwrap();
            write_private(&capture_file, &bytes);
            let mut changed: Publication = serde_json::from_slice(&published).unwrap();
            changed.partitions[0].capture_hash = digest(&bytes);
            write_private(&path, &serde_json::to_vec(&changed).unwrap());
            assert!(
                ReadyView::load_at(&checkpoint, &proof("successor"), &target, &[], &[], &ledger)
                    .is_err()
            );
        }
        write_private(&path, &published);
        write_private(&capture_file, b"different capture");
        assert!(
            ReadyView::load_at(&checkpoint, &proof("successor"), &target, &[], &[], &ledger)
                .is_err()
        );
        assert_eq!(fs::read(path).unwrap(), published);
        assert!(
            !checkpoint.exists(),
            "reading paused history cannot create a checkpoint"
        );
    }
    #[test]
    fn ready_proof_routes_requested_source_before_unrelated_payloads_and_retention() {
        let directory = private_root();
        let checkpoint = directory.path().join("daemon-upgrade.json");
        let target = directory.path().join("cagentsd");
        write_private(&target, b"fixture daemon; never executed");
        let unrelated = serde_json::json!({ "version":999, "target":target, "partitions":[{
            "source":proof("source-a"), "checkpoint_hash":"missing", "chats":"old malformed payload"
        }] });
        write_private(
            &checkpoint.with_file_name(FILE),
            &serde_json::to_vec(&unrelated).unwrap(),
        );
        assert!(
            ReadyView::load_at_with(
                &checkpoint,
                Some(&proof("source-b")),
                &proof("successor"),
                &target,
                &[],
                &[],
                |_| panic!("unrelated A must not read B retention")
            )
            .unwrap()
            .is_none()
        );
        assert!(
            ReadyView::load_at_with(
                &checkpoint,
                Some(&proof("source-a")),
                &proof("successor"),
                &target,
                &[],
                &[],
                |_| panic!("matching malformed payload fails before retention")
            )
            .is_err()
        );

        let mut original = source(crate::agent::Provider::Claude, directory.path());
        original.proof = Some(proof("source-b"));
        let snapshot = super::super::super::super::floor::StoppedSnapshot {
            source: original.clone(),
            snapshot: Default::default(),
            limitation: None,
        };
        let capture = CapturedCensus {
            producer: Some(CaptureProducer::Acknowledged {
                job: uuid::Uuid::new_v4().to_string(),
                request_hash: "a".repeat(64),
            }),
            source: proof("source-b"),
            checkpoint_hash: Some("b".repeat(64)),
            census: Census {
                chats: vec![original.clone()],
                snapshots: vec![snapshot.clone()],
                ..Default::default()
            }
            .into(),
            windows: vec![],
        };
        let bytes = serde_json::to_vec(&capture).unwrap();
        write_private(&bound_capture_path(&checkpoint, &"b".repeat(64)), &bytes);
        let partition = Partition {
            source: proof("source-b"),
            checkpoint_hash: "b".repeat(64),
            capture_hash: digest(&bytes),
            chats: vec![original.clone()],
            aliases: vec![],
            terminals: vec![],
        };
        let mut publication = serde_json::to_value(Publication {
            version: 1,
            serving: proof("successor"),
            target: target.clone(),
            target_hash: executable_hash(&target).unwrap(),
            partitions: vec![partition],
        })
        .unwrap();
        publication["partitions"]
            .as_array_mut()
            .unwrap()
            .push(unrelated["partitions"][0].clone());
        write_private(
            &checkpoint.with_file_name(FILE),
            &serde_json::to_vec(&publication).unwrap(),
        );
        let mut stopped = super::super::super::super::floor::Record::new(
            proof("source-b"),
            vec![original.clone()],
            vec![],
        );
        stopped.snapshots.push(snapshot);
        let view = ReadyView::load_at_with(
            &checkpoint,
            Some(&proof("source-b")),
            &proof("successor"),
            &target,
            &[],
            &[],
            |requested| {
                assert_eq!(requested, &proof("source-b"));
                Ok(super::super::Retention(Some(stopped.clone())))
            },
        )
        .unwrap()
        .unwrap();
        assert!(view.paused_chat(&original));
        stopped.snapshots.clear();
        assert!(
            ReadyView::load_at_with(
                &checkpoint,
                Some(&proof("source-b")),
                &proof("successor"),
                &target,
                &[],
                &[],
                |_| Ok(super::super::Retention(Some(stopped.clone())))
            )
            .is_err(),
            "an immutable publication and capture cannot replace a removed current page"
        );
    }
    #[test]
    fn ready_source_routing_ignores_unsafe_or_symlinked_unrouteable_history() {
        let directory = private_root();
        let checkpoint = directory.path().join("daemon-upgrade.json");
        let target = directory.path().join("cagentsd");
        let publication = checkpoint.with_file_name(FILE);
        let unrelated = serde_json::to_vec(&serde_json::json!({
            "source":proof("source-a"), "partitions":[{"source":proof("source-a")}]
        }))
        .unwrap();
        for symlinked in [false, true] {
            if symlinked {
                let old = directory.path().join("old-a.json");
                write_private(&old, &unrelated);
                std::os::unix::fs::symlink(old, &publication).unwrap();
            } else {
                write_private(&publication, &unrelated);
                fs::set_permissions(&publication, fs::Permissions::from_mode(0o644)).unwrap();
            }
            for source in [proof("source-a"), proof("source-b")] {
                assert!(
                    ReadyView::load_at_with(
                        &checkpoint,
                        Some(&source),
                        &proof("successor"),
                        &target,
                        &[],
                        &[],
                        |_| panic!("unrouteable data must never reach retained history")
                    )
                    .unwrap()
                    .is_none(),
                    "unknown unsafe data cannot supply any positive paused proof"
                );
            }
            assert!(
                ReadyView::load_at_with(
                    &checkpoint,
                    None,
                    &proof("successor"),
                    &target,
                    &[],
                    &[],
                    |_| panic!("strict file refusal precedes retained history")
                )
                .is_err()
            );
            fs::remove_file(&publication).unwrap();
        }
    }
}
