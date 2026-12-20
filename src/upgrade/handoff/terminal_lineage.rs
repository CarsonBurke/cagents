//! Immutable history pages, published before an artifact may reference them.
//! An interrupted publication leaves only unreferenced pages. History is
//! continuity evidence and cannot confer custody or authorize a recipe.
use super::*;
use crate::terminal_ipc::UpgradeRelaunch;
use std::collections::BTreeMap;

pub(crate) type TerminalHistories = BTreeMap<crate::model::TerminalId, Reference>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    sources: Option<String>,
    relaunches: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Link<T> {
    prior: Option<String>,
    entry: T,
}

fn canonical_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(feature = "host")]
fn holder_binding_name(
    record: &crate::terminal::holder::Record,
    owner: [u8; 32],
) -> Result<String, String> {
    let identity = serde_json::to_vec(&(record, owner)).map_err(|error| error.to_string())?;
    Ok(format!(
        "holder-{}",
        base16ct::lower::encode_string(&Sha256::digest(identity))
    ))
}

impl Reference {
    pub(super) fn is_well_formed(&self) -> bool {
        self.sources.as_deref().is_some_and(canonical_digest)
            && self.relaunches.as_deref().is_none_or(canonical_digest)
    }
}

impl Store {
    fn terminal_history_store(&self, create: bool) -> Result<Self, String> {
        let directory = Path::new("lineage");
        if create {
            let created = fs_safety::create_directory_beneath(&self.root, directory, 0o700)
                .map_err(|error| error.to_string())?;
            if let fs_safety::DirectoryCreation::Unverified { reason, .. } = &created {
                return Err(format!(
                    "Upgrade lineage directory could not be verified: {reason}"
                ));
            }
            let archive = Self::from_private_root(created.into_directory())?;
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())?;
            return Ok(archive);
        }
        Self::observe_directory(&self.root.path().join(directory))?
            .ok_or_else(|| "The terminal lineage store is missing".into())
    }

    #[cfg(any(feature = "host", test))]
    pub fn archive_terminal_history(
        &self,
        sources: &[TerminalSession],
        relaunches: &[UpgradeRelaunch],
    ) -> Result<Reference, String> {
        let archive = self.terminal_history_store(true)?;
        Ok(Reference {
            sources: archive.write_history(sources)?,
            relaunches: archive.write_history(relaunches)?,
        })
    }

    fn write_history<T: Serialize>(&self, entries: &[T]) -> Result<Option<String>, String> {
        let mut prior = None;
        for entry in entries {
            prior = Some(self.append_history(prior, entry)?);
        }
        if prior.is_some() {
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())?;
        }
        Ok(prior)
    }

    fn append_history<T: Serialize>(
        &self,
        prior: Option<String>,
        entry: &T,
    ) -> Result<String, String> {
        let link = Link { prior, entry };
        let bytes = encode_bounded(&link, "One upgrade lineage page exceeds its byte limit")?;
        let digest = base16ct::lower::encode_string(&Sha256::digest(&bytes));
        if let Some(saved) = self.read_named(&digest)? {
            if saved != bytes {
                return Err("An immutable upgrade lineage page changed".into());
            }
        } else {
            self.publish_lineage_page(&digest, &bytes)?;
        }
        Ok(digest)
    }

    fn publish_lineage_page(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        if let Err(error) = self.create_named(name, bytes) {
            if self.read_named(name)?.as_deref() != Some(bytes) {
                return Err(error);
            }
            fs_safety::sync_directory(&self.root).map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    #[cfg(feature = "host")]
    pub fn write_holder_lineage_binding(
        &self,
        record: &crate::terminal::holder::Record,
        owner: [u8; 32],
        history: &Option<Reference>,
    ) -> Result<(), String> {
        let archive = self.terminal_history_store(true)?;
        let name = holder_binding_name(record, owner)?;
        let bytes = serde_json::to_vec(history).map_err(|error| error.to_string())?;
        archive.publish_lineage_page(&name, &bytes)
    }

    #[cfg(feature = "host")]
    pub(crate) fn read_holder_lineage_binding(
        record: &crate::terminal::holder::Record,
        owner: [u8; 32],
    ) -> Result<Option<Option<Reference>>, String> {
        let Some(store) = Self::observe_existing()? else {
            return Ok(None);
        };
        let directory = store.path.with_file_name("lineage");
        let Some(archive) = Self::observe_directory(&directory)? else {
            return Ok(None);
        };
        archive
            .read_named(&holder_binding_name(record, owner)?)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
            .transpose()
    }

    #[cfg(feature = "host")]
    pub fn extend_holder_history(
        &self,
        prior: &Reference,
        source: &TerminalSession,
    ) -> Result<Reference, String> {
        let archive = self.terminal_history_store(true)?;
        let sources = archive.append_history(prior.sources.clone(), source)?;
        fs_safety::sync_directory(&archive.root).map_err(|error| error.to_string())?;
        Ok(Reference {
            sources: Some(sources),
            relaunches: prior.relaunches.clone(),
        })
    }

    #[cfg(feature = "host")]
    pub fn verifies_holder_edge(
        &self,
        reference: &Reference,
        prior: &Reference,
        immediate: &TerminalSession,
    ) -> Result<bool, String> {
        if !reference.is_well_formed() {
            return Ok(false);
        }
        let archive = self.terminal_history_store(false)?;
        let head = archive.read_history_link::<TerminalSession>(
            reference
                .sources
                .as_deref()
                .expect("well-formed source head"),
        )?;
        Ok(head.entry == *immediate
            && head.prior == prior.sources
            && reference.relaunches == prior.relaunches)
    }

    pub fn read_terminal_history(
        &self,
        reference: &Reference,
    ) -> Result<(Vec<TerminalSession>, Vec<UpgradeRelaunch>), String> {
        if !reference.is_well_formed() {
            return Err("Malformed terminal lineage reference".into());
        }
        let archive = self.terminal_history_store(false)?;
        Ok((
            archive.read_history(reference.sources.clone())?,
            archive.read_history(reference.relaunches.clone())?,
        ))
    }

    fn read_history<T: serde::de::DeserializeOwned>(
        &self,
        next: Option<String>,
    ) -> Result<Vec<T>, String> {
        let mut entries = Vec::new();
        self.visit_history(next, |entry| {
            entries.push(entry);
            true
        })?;
        entries.reverse();
        Ok(entries)
    }

    fn visit_history<T: serde::de::DeserializeOwned>(
        &self,
        mut next: Option<String>,
        mut visit: impl FnMut(T) -> bool,
    ) -> Result<(), String> {
        while let Some(digest) = next {
            let link = self.read_history_link(&digest)?;
            if !visit(link.entry) {
                break;
            }
            next = link.prior;
        }
        Ok(())
    }

    fn read_history_link<T: serde::de::DeserializeOwned>(
        &self,
        digest: &str,
    ) -> Result<Link<T>, String> {
        if !canonical_digest(digest) {
            return Err("Malformed upgrade lineage page reference".into());
        }
        let bytes = self
            .read_named(digest)?
            .ok_or("A referenced upgrade lineage page is missing")?;
        if base16ct::lower::encode_string(&Sha256::digest(&bytes)) != digest {
            return Err("A referenced upgrade lineage page changed".into());
        }
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())
    }

    pub(crate) fn archive_recovery_chats(
        &self,
        sources: &[chat::Session],
    ) -> Result<Option<String>, String> {
        self.terminal_history_store(true)?.write_history(sources)
    }

    pub(crate) fn read_recovery_chats(&self, head: String) -> Result<Vec<chat::Session>, String> {
        self.terminal_history_store(false)?.read_history(Some(head))
    }

    #[cfg(feature = "host")]
    pub fn append_native_source(
        &self,
        head: Option<String>,
        source: &chat::Session,
    ) -> Result<String, String> {
        let archive = self.terminal_history_store(true)?;
        let head = archive.append_history(head, source)?;
        fs_safety::sync_directory(&archive.root).map_err(|error| error.to_string())?;
        Ok(head)
    }

    #[cfg(feature = "host")]
    pub fn visit_native_sources(
        head: &str,
        visit: impl FnMut(chat::Session) -> bool,
    ) -> Result<(), String> {
        let store = Self::observe_existing()?.ok_or("The native lineage store is missing")?;
        store
            .terminal_history_store(false)?
            .visit_history(Some(head.into()), visit)
    }

    #[cfg(any(feature = "host", test))]
    pub(crate) fn compact_terminal_witnesses(
        &self,
        descriptors: &mut [crate::terminal_ipc::TerminalDescriptor],
    ) -> Result<TerminalHistories, String> {
        let mut histories = TerminalHistories::new();
        for descriptor in descriptors {
            if descriptor.upgrade_sources.len() <= 1 {
                continue;
            }
            let reference = self.archive_terminal_history(
                &descriptor.upgrade_sources,
                &descriptor.upgrade_relaunches,
            )?;
            histories.insert(descriptor.session.id, reference);
            descriptor.upgrade_sources.clear();
            descriptor.upgrade_relaunches.clear();
        }
        Ok(histories)
    }

    pub(crate) fn expand_terminal_witnesses(
        checkpoint: &Path,
        descriptors: &mut [crate::terminal_ipc::TerminalDescriptor],
        mut histories: TerminalHistories,
    ) -> Result<(), String> {
        if histories.is_empty() {
            return Ok(());
        }
        let directory = checkpoint
            .parent()
            .ok_or("Recovery storage has no directory")?;
        let store =
            Self::observe_directory(directory)?.ok_or("Recovery lineage store disappeared")?;
        for descriptor in descriptors {
            let Some(reference) = histories.remove(&descriptor.session.id) else {
                continue;
            };
            if !descriptor.upgrade_sources.is_empty() || !descriptor.upgrade_relaunches.is_empty() {
                return Err("Recovery terminal has multiple lineage representations".into());
            }
            let (sources, relaunches) = store.read_terminal_history(&reference)?;
            if sources.len() <= 1
                || sources
                    .iter()
                    .any(|source| source.id != descriptor.session.id)
                || relaunches
                    .iter()
                    .any(|entry| entry.source.id != descriptor.session.id)
            {
                return Err("Recovery terminal history does not identify its owner".into());
            }
            descriptor.upgrade_sources = sources;
            descriptor.upgrade_relaunches = relaunches;
        }
        if !histories.is_empty() {
            return Err("Recovery history refers to an unissued terminal".into());
        }
        Ok(())
    }

    #[cfg(any(feature = "host", test))]
    pub(crate) fn archive_chat_aliases(
        &self,
        aliases: &[ChatSource],
    ) -> Result<Option<String>, String> {
        self.terminal_history_store(true)?.write_history(aliases)
    }

    pub(crate) fn read_chat_aliases(&self, head: String) -> Result<Vec<ChatSource>, String> {
        self.terminal_history_store(false)?.read_history(Some(head))
    }

    /// Preserve an inline edge for the old reader, including its accepted
    /// relaunch. The compact checkpoint's reference covers all other edges.
    #[cfg(any(feature = "host", test))]
    pub(super) fn checkpoint_with_terminal_history(
        &self,
        mut checkpoint: Checkpoint,
    ) -> Result<Checkpoint, String> {
        checkpoint.validate()?;
        let mut references = BTreeMap::new();
        for (source, sources, relaunches) in checkpoint.terminal_lineages_mut() {
            if sources.len() > 1 {
                let reference = self.archive_terminal_history(sources, relaunches)?;
                references.insert(source.id, reference);
                keep_immediate_edge(source, sources, relaunches);
            }
        }
        checkpoint.terminal_history = references;
        Ok(checkpoint)
    }

    pub(super) fn expand_terminal_history(
        &self,
        mut checkpoint: Checkpoint,
    ) -> Result<Checkpoint, String> {
        let mut references = std::mem::take(&mut checkpoint.terminal_history);
        for (source, sources, relaunches) in checkpoint.terminal_lineages_mut() {
            let Some(reference) = references.remove(&source.id) else {
                continue;
            };
            let (history, accepted) = self.read_terminal_history(&reference)?;
            if history.len() <= 1
                || sources.as_slice() != &history[history.len() - 1..]
                || !relaunches.iter().eq(accepted.iter().filter(|entry| {
                    entry.source == *source || Some(&entry.source) == history.last()
                }))
            {
                return Err("Terminal lineage does not match its checkpoint edge".into());
            }
            *sources = history;
            *relaunches = accepted;
        }
        if !references.is_empty() {
            return Err("Terminal lineage does not name an issued checkpoint owner".into());
        }
        checkpoint.validate()?;
        Ok(checkpoint)
    }
}

impl Checkpoint {
    pub(super) fn terminal_lineages_mut(
        &mut self,
    ) -> impl Iterator<
        Item = (
            &TerminalSession,
            &mut Vec<TerminalSession>,
            &mut Vec<UpgradeRelaunch>,
        ),
    > {
        self.terminals
            .iter_mut()
            .map(|row| (&row.source, &mut row.previous_sources, &mut row.relaunches))
            .chain(
                self.carried
                    .iter_mut()
                    .map(|row| (&row.source, &mut row.previous_sources, &mut row.relaunches)),
            )
    }
}

#[cfg(any(feature = "host", test))]
fn keep_immediate_edge(
    source: &TerminalSession,
    sources: &mut Vec<TerminalSession>,
    relaunches: &mut Vec<UpgradeRelaunch>,
) {
    let previous = sources.pop().expect("archived earlier edges");
    sources.clear();
    sources.push(previous);
    relaunches.retain(|entry| entry.source == *source || Some(&entry.source) == sources.last());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BootId, HostIncarnation, HostSessionId, TerminalContinuity, TerminalId};
    use crate::terminal_ipc::{TerminalDescriptor, TerminalLineage, TerminalLineageEvidence};
    use std::os::unix::fs::PermissionsExt;

    fn proof(generation: usize) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(format!("owner-{generation}")),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new(format!("generation-{generation}")),
        }
    }

    fn source(id: TerminalId, proof: &HostSessionProof, launch: &LaunchRecipe) -> TerminalSession {
        TerminalSession {
            id,
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        }
    }

    #[test]
    fn fixed_census_checkpoints_and_witnesses_keep_old_sources_past_the_inline_limit() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let mut shell = LaunchRecipe::shell(directory.path().into()).unwrap();
        shell
            .environment
            .insert("FIXTURE".into(), "x".repeat(512 * 1024));
        let mut agent = shell.clone();
        agent.program = "claude".into();
        agent.arguments.clear();
        let mut first_launch = agent.clone();
        first_launch.arguments = vec!["--resume".into(), uuid::Uuid::new_v4().to_string()];
        let picker = crate::model::agent_recovery::picker_recipe(&agent).unwrap();
        let ids = [TerminalId::new(), TerminalId::new()];
        let mut checkpoint = Checkpoint::new(
            proof(0),
            vec![Terminal {
                source: source(ids[0], &proof(0), &first_launch),
                previous_sources: vec![],
                relaunches: vec![],
                recipe: agent.clone(),
                options: TerminalSpawnOptions::default(),
            }],
            vec![Carried {
                source: source(ids[1], &proof(0), &shell),
                previous_sources: vec![],
                relaunches: vec![],
                options: TerminalSpawnOptions::default(),
            }],
            vec![],
        );
        checkpoint.phase = Phase::Ready;
        let oldest = checkpoint.terminals[0].source.clone();
        let accepted = UpgradeRelaunch {
            source: oldest.clone(),
            recipe: agent.clone(),
        };
        checkpoint.terminals[0].relaunches.push(accepted.clone());
        let mut compact_bytes = 0;
        for generation in 0..=9 {
            let current = proof(generation);
            if generation != 0 {
                let terminal = &mut checkpoint.terminals[0];
                terminal.recipe.clone_from(&picker);
                terminal.previous_sources.push(std::mem::replace(
                    &mut terminal.source,
                    source(ids[0], &current, &agent),
                ));
                let carried = &mut checkpoint.carried[0];
                carried.previous_sources.push(std::mem::replace(
                    &mut carried.source,
                    source(ids[1], &current, &shell),
                ));
                checkpoint.proof = current;
            }
            store.save(&checkpoint).unwrap();
            let bytes = store.read_bytes().unwrap().unwrap();
            let digest = base16ct::lower::encode_string(&Sha256::digest(&bytes));
            let read = store.load_for_restore(Some(&digest)).unwrap().unwrap();
            assert_eq!(
                read.terminals[0].previous_sources,
                checkpoint.terminals[0].previous_sources
            );
            assert_eq!(
                read.carried[0].previous_sources,
                checkpoint.carried[0].previous_sources
            );
            assert_eq!(read.terminals[0].relaunches, vec![accepted.clone()]);
            let inline = decode_checkpoint(&bytes).unwrap();
            assert!(inline.terminals[0].previous_sources.len() <= 1);
            assert!(inline.carried[0].previous_sources.len() <= 1);
            if generation == 3 {
                compact_bytes = bytes.len();
            }
            if generation > 3 {
                assert!(bytes.len().abs_diff(compact_bytes) < 32);
            }
        }
        assert!(
            encode_checkpoint(&checkpoint)
                .unwrap_err()
                .contains("8 MiB")
        );

        let terminal = &checkpoint.terminals[0];
        let mut descriptor = TerminalDescriptor::relaunchable(ids[0], agent.clone(), None);
        descriptor.session = terminal.source.clone();
        descriptor.upgrade_sources = terminal.previous_sources.clone();
        descriptor.upgrade_relaunches = terminal.relaunches.clone();
        let token = uuid::Uuid::new_v4();
        descriptor.lineage = Some(
            TerminalLineage::from_history(
                token,
                &descriptor.upgrade_sources,
                &descriptor.upgrade_relaunches,
            )
            .unwrap(),
        );
        let mut evidence = [descriptor.clone()];
        let references = store.compact_terminal_witnesses(&mut evidence).unwrap();
        assert!(serde_json::to_vec(&(&evidence, &references)).unwrap().len() < 600 * 1024);
        Store::expand_terminal_witnesses(&store.path, &mut evidence, references).unwrap();
        assert_eq!(evidence[0], descriptor);
        assert_eq!(
            TerminalLineageEvidence::source_match(&oldest, &evidence[0].upgrade_sources[0]),
            Some(4)
        );
        assert_eq!(evidence[0].upgrade_relaunches, vec![accepted]);
        let mut forged = oldest;
        forged.launch.arguments.push("--unissued".into());
        assert!(
            evidence[0]
                .upgrade_sources
                .iter()
                .all(|issued| { TerminalLineageEvidence::source_match(&forged, issued).is_none() })
        );
    }

    #[test]
    fn interrupted_history_publication_keeps_the_old_checkpoint_and_fails_closed_on_loss() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let launch = LaunchRecipe::shell(directory.path().into()).unwrap();
        let id = TerminalId::new();
        let mut checkpoint = Checkpoint::new(
            proof(2),
            vec![],
            vec![Carried {
                source: source(id, &proof(2), &launch),
                previous_sources: vec![
                    source(id, &proof(0), &launch),
                    source(id, &proof(1), &launch),
                ],
                relaunches: vec![],
                options: TerminalSpawnOptions::default(),
            }],
            vec![],
        );
        // An old writer still has all of its issued sources inline.
        let legacy = encode_checkpoint(&checkpoint).unwrap();
        store.write_named(FILE, &legacy).unwrap();
        let legacy_digest = base16ct::lower::encode_string(&Sha256::digest(&legacy));
        assert!(
            store
                .transition_restore_phase("foreign", Phase::Ready)
                .is_err()
        );
        let ready_digest = store
            .transition_restore_phase(&legacy_digest, Phase::Ready)
            .unwrap();
        let ready = store.read_bytes().unwrap().unwrap();
        let restoring_digest = store
            .transition_restore_phase(&ready_digest, Phase::Restoring)
            .unwrap();
        let restoring = store.read_bytes().unwrap().unwrap();
        assert!(
            decode_checkpoint(&restoring)
                .unwrap()
                .terminal_history
                .is_empty()
        );
        assert_eq!(
            store
                .transition_restore_phase(&restoring_digest, Phase::Ready)
                .unwrap(),
            ready_digest,
        );
        assert_eq!(store.read_bytes().unwrap().unwrap(), ready);
        store.write_named(FILE, &legacy).unwrap();
        let compact = store
            .checkpoint_with_terminal_history(checkpoint.clone())
            .unwrap();
        assert_eq!(store.read_bytes().unwrap().unwrap(), legacy);
        assert_eq!(
            store.load().unwrap().unwrap().carried[0].previous_sources,
            checkpoint.carried[0].previous_sources
        );
        let head = compact.terminal_history[&id].sources.as_deref().unwrap();
        let page = directory.path().join("lineage").join(head);
        let saved_page = std::fs::read(&page).unwrap();

        checkpoint.phase = Phase::Ready;
        let archive_dir = page.parent().unwrap();
        std::fs::set_permissions(archive_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(store.save(&checkpoint).is_err());
        assert_eq!(store.read_bytes().unwrap().unwrap(), legacy);
        std::fs::set_permissions(archive_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        store.save(&checkpoint).unwrap();
        let published = store.read_bytes().unwrap().unwrap();
        let digest = base16ct::lower::encode_string(&Sha256::digest(&published));
        std::fs::remove_file(&page).unwrap();
        assert!(validate_checkpoint_at(&store.path, &published).is_err());
        assert!(store.load_for_restore(Some(&digest)).is_err());
        assert_eq!(store.read_bytes().unwrap().unwrap(), published);
        let archive = store.terminal_history_store(false).unwrap();
        archive.create_named(head, &saved_page).unwrap();
        assert!(store.load_for_restore(Some(&digest)).is_ok());
    }
}
