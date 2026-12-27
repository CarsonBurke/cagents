pub(super) mod codex;

use super::{
    Sidecar, Staged, Staging, open_directory, stage_transcript, verify_existing_transcript,
};
use crate::{agent::Provider, fs_safety::Root};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fs, io,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const ENTRY_LIMIT: usize = 262_144;

pub struct Inventory {
    provider: Provider,
    home: Root,
    transcripts: BTreeMap<(Option<PathBuf>, Uuid), Transcript>,
}

#[derive(PartialEq, Eq)]
enum Transcript {
    File(PathBuf),
    Indexed,
    Ambiguous,
}

impl Transcript {
    fn path(&self, id: Uuid) -> Result<&Path, String> {
        match self {
            Self::File(relative) => Ok(relative),
            Self::Indexed => Err(format!(
                "Codex thread {id} has a separate rollout revision. Its selected history cannot be transferred by copying transcript files."
            )),
            Self::Ambiguous => {
                Err("The account has more than one transcript for a conversation".into())
            }
        }
    }
}

impl Inventory {
    pub fn read(provider: Provider, home: &Path) -> Result<Self, String> {
        let home = home.canonicalize().map_err(|error| error.to_string())?;
        crate::secure_file::validate_owned_directory(&home).map_err(|error| error.to_string())?;
        let home = open_directory(&home).map_err(|error| error.to_string())?;
        let mut inventory = Self {
            provider,
            home,
            transcripts: BTreeMap::new(),
        };
        let mut budget = ENTRY_LIMIT;
        match provider {
            Provider::Claude => inventory.scan(Path::new("projects"), 1, false, &mut budget)?,
            Provider::Codex => {
                // Match the exact-thread reader, including flat legacy rollouts.
                inventory.scan(Path::new("sessions"), 3, true, &mut budget)?;
                inventory.scan(Path::new("archived_sessions"), 0, true, &mut budget)?;
            }
            _ => return Err("This provider does not support account history transfer".into()),
        }
        if inventory
            .transcripts
            .values()
            .any(|entry| *entry == Transcript::Ambiguous)
        {
            return Err("The account has more than one transcript for a conversation".into());
        }
        Ok(inventory)
    }

    fn scan(
        &mut self,
        directory: &Path,
        depth: usize,
        files_here: bool,
        budget: &mut usize,
    ) -> Result<(), String> {
        let path = self.home.path().join(directory);
        crate::secure_file::reject_symlink_components(&path).map_err(|error| error.to_string())?;
        let entries = match fs::read_dir(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result.map_err(|error| error.to_string())?,
        };
        for entry in entries {
            *budget = budget
                .checked_sub(1)
                .ok_or("Account history is too large to inspect")?;
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name();
            let kind = entry.file_type().map_err(|error| error.to_string())?;
            let relative = directory.join(&name);
            if depth > 0 && kind.is_symlink() {
                return Err("An account history entry is a symbolic link".into());
            }
            if depth > 0 && kind.is_dir() {
                self.scan(&relative, depth - 1, true, budget)?;
            } else if files_here {
                self.record(directory, relative, kind)?;
            }
        }
        Ok(())
    }

    fn record(
        &mut self,
        directory: &Path,
        relative: PathBuf,
        kind: fs::FileType,
    ) -> Result<(), String> {
        let (project, id, versioned) = if self.provider == Provider::Codex {
            let Some((id, versioned)) = codex::identity(&relative) else {
                return Ok(());
            };
            (None, id, versioned)
        } else {
            let Some(id) = self.provider.session_file_id(&relative) else {
                return Ok(());
            };
            // Claude looks up an ID inside its working directory's project.
            let project = directory
                .file_name()
                .map(crate::agent::claude::transcript_project_directory_key)
                .map(PathBuf::from);
            (
                project,
                Uuid::parse_str(&id).map_err(|error| error.to_string())?,
                false,
            )
        };
        if !kind.is_file() {
            return Err("An account transcript is not a regular file".into());
        }
        match self.transcripts.entry((project, id)) {
            Entry::Vacant(entry) => {
                entry.insert(if versioned {
                    Transcript::Indexed
                } else {
                    Transcript::File(relative)
                });
            }
            Entry::Occupied(mut entry) => {
                let selected = entry.get_mut();
                if versioned {
                    // Count the stable thread once, even with several revisions.
                    *selected = Transcript::Indexed;
                } else if let Transcript::File(existing) = selected {
                    if self.provider == Provider::Codex
                        && codex::plain_sibling(existing) == codex::plain_sibling(&relative)
                    {
                        // Codex prefers the plain sibling when both are present.
                        *existing = codex::plain_sibling(existing);
                    } else {
                        *selected = Transcript::Ambiguous;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn count(&self) -> usize {
        self.transcripts.len()
    }

    pub fn home(&self) -> &Root {
        &self.home
    }

    /// Prepares copies of every transcript for `target`. One that already has
    /// all of a conversation, and maybe went on with it, keeps its own.
    pub fn stage_to(&self, target: &Self) -> Result<Vec<Staged>, String> {
        fn uncopied(error: impl std::fmt::Display) -> String {
            let error = error.to_string();
            let error = error.trim_end_matches('.');
            format!(
                "{error}. No chat was copied. Choose another account, or leave the chats with this one."
            )
        }
        if self.provider != target.provider
            || self.home.path().starts_with(target.home.path())
            || target.home.path().starts_with(self.home.path())
        {
            return Err("Choose a distinct account home for the same provider".into());
        }
        if self.provider == Provider::Codex {
            self.validate_codex_transfer(target).map_err(uncopied)?;
        }
        let mut cleaned = BTreeSet::new();
        self.transcripts
            .iter()
            .map(|(key, transcript)| {
                let relative = transcript.path(key.1).map_err(uncopied)?;
                let target_relative = target.destination(key, relative).map_err(uncopied)?;
                let source = self.home.path().join(relative);
                let destination = target.home.path().join(target_relative);
                let clean = destination
                    .parent()
                    .is_some_and(|parent| cleaned.insert(parent.to_owned()));
                if relative == target_relative {
                    // Codex appends only after materializing a compressed
                    // file. Extra bytes in a .zst copy aren't a continuation.
                    let accept_extension = !(self.provider == Provider::Codex
                        && target_relative.extension().is_some_and(|ext| ext == "zst"));
                    stage_transcript(
                        source,
                        destination,
                        Staging::Idle {
                            clean,
                            accept_extension,
                        },
                    )
                    .and_then(|mut staged| {
                        if self.provider == Provider::Claude {
                            staged.sidecar =
                                Some(Sidecar::stage(&staged.source, &staged.destination)?);
                        }
                        Ok(staged)
                    })
                } else {
                    verify_existing_transcript(source, destination, codex::decoded)
                }
                .map_err(|error| {
                    uncopied(format_args!(
                        "Could not prepare a transcript on the target account: {error}"
                    ))
                })
            })
            .collect()
    }

    fn destination<'a>(
        &'a self,
        key: &(Option<PathBuf>, Uuid),
        relative: &'a Path,
    ) -> Result<&'a Path, String> {
        let Some(existing) = self.transcripts.get(key) else {
            return Ok(relative);
        };
        let existing = existing.path(key.1)?;
        // Resuming a compressed copy materializes a plain rollout before
        // appending, so its decoded prefix is compared.
        if existing == relative
            || (self.provider == Provider::Codex && codex::plain_sibling(relative) == existing)
        {
            return Ok(existing);
        }
        Err("The target account has a transcript for this conversation at a different path".into())
    }

    fn validate_codex_transfer(&self, target: &Self) -> Result<(), String> {
        let source_home = self.home.path();
        let target_home = target.home.path();
        let source_index = codex::index(source_home)?;
        let target_index = codex::index(target_home)?;
        for (key, transcript) in &self.transcripts {
            let id = key.1;
            let relative = transcript.path(id)?;
            let target_relative = target.destination(key, relative)?;
            codex::check_metadata(&source_home.join(relative), id).map_err(|error| {
                format!("Codex thread {id} cannot be transferred safely. {error}")
            })?;
            codex::check_pointer(source_index.as_ref(), source_home, id, relative)?;
            codex::check_pointer(target_index.as_ref(), target_home, id, target_relative)?;
        }
        Ok(())
    }

    /// Checks what was published against `target` as it was read before.
    pub fn verify_published(&self, target: &Self) -> Result<(), String> {
        if self.provider != Provider::Codex {
            return Ok(());
        }
        // Codex started outside cagents can archive, compress or revert a
        // thread while copies are being published. Recheck before signing out.
        const CHANGED: &str = "The Codex rollout selection changed during transfer";
        let source = Self::read(self.provider, self.home.path())?;
        let published = Self::read(target.provider, target.home.path())?;
        if source.transcripts != self.transcripts {
            return Err(CHANGED.into());
        }
        for (key, transcript) in &self.transcripts {
            let relative = transcript.path(key.1)?;
            let expected = target.destination(key, relative)?;
            let actual = published
                .transcripts
                .get(key)
                .map(|entry| entry.path(key.1))
                .transpose()?;
            if actual != Some(expected) {
                return Err(CHANGED.into());
            }
        }
        source.validate_codex_transfer(&published)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_refuses_a_target_copy_under_another_hash_for_the_same_project() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        let cwd = format!("/{}", "p".repeat(220));
        let prefix = format!("-{}-", "p".repeat(199));
        let id = Uuid::new_v4().to_string();
        let mut copies = Vec::new();
        for (home, suffix) in [(&source, "first"), (&target, "second")] {
            let project = home.join("projects").join(format!("{prefix}{suffix}"));
            fs::create_dir_all(&project).unwrap();
            let transcript = project.join(format!("{id}.jsonl"));
            fs::write(&transcript, b"conversation").unwrap();
            assert_eq!(
                crate::agent::claude::transcript(home, Path::new(&cwd), &id).unwrap(),
                transcript.canonicalize().unwrap()
            );
            copies.push(transcript);
        }
        let original = Inventory::read(Provider::Claude, &source).unwrap();
        let destination = Inventory::read(Provider::Claude, &target).unwrap();
        assert!(
            matches!(original.stage_to(&destination), Err(error) if error.contains("different path"))
        );
        assert!(
            !target
                .join("projects")
                .join(format!("{prefix}first"))
                .exists()
        );
        for path in copies {
            assert_eq!(fs::read(path).unwrap(), b"conversation");
        }
    }

    #[test]
    fn claude_counts_top_level_project_transcripts_and_preserves_project_paths() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        let project = Path::new("projects/-work-project");
        let id = Uuid::new_v4();
        let relative = project.join(format!("{id}.jsonl"));
        fs::create_dir_all(source.join(project).join("subagents")).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join(&relative), b"conversation").unwrap();
        fs::write(
            source
                .join(project)
                .join("subagents")
                .join(format!("{id}.jsonl")),
            b"nested",
        )
        .unwrap();
        fs::write(source.join("fixture-login"), b"private fixture login").unwrap();
        fs::write(source.join("projects/settings.json"), b"config").unwrap();

        let inventory = Inventory::read(Provider::Claude, &source).unwrap();
        assert_eq!(inventory.count(), 1);
        let destination = Inventory::read(Provider::Claude, &target).unwrap();
        for copy in inventory.stage_to(&destination).unwrap() {
            copy.commit(destination.home()).unwrap();
        }
        let destination = Inventory::read(Provider::Claude, &target).unwrap();
        let identical = inventory.stage_to(&destination).unwrap();
        assert_eq!(identical.len(), 1);
        assert!(identical[0].temporary.is_none());
        for copy in identical {
            copy.commit(destination.home()).unwrap();
        }
        assert_eq!(fs::read(target.join(&relative)).unwrap(), b"conversation");
        assert_eq!(fs::read(source.join(&relative)).unwrap(), b"conversation");
        assert!(!target.join("fixture-login").exists());
        assert!(!target.join(project).join("subagents").exists());
        std::os::unix::fs::symlink(source.join(project), source.join("projects/-alias")).unwrap();
        assert!(
            Inventory::read(Provider::Claude, &source)
                .err()
                .unwrap()
                .contains("symbolic link")
        );
    }

    /// Copies every chat of one Claude home to another, as an archive does.
    fn copy(
        source: &Path,
        target: &Path,
    ) -> Result<Vec<crate::account::remote::LeftOutFile>, String> {
        let destination = Inventory::read(Provider::Claude, target)?;
        let mut left_out = Vec::new();
        for transcript in Inventory::read(Provider::Claude, source)?.stage_to(&destination)? {
            left_out.extend(transcript.commit(destination.home())?);
        }
        Ok(left_out)
    }

    #[test]
    fn a_chat_that_went_on_at_the_target_does_not_stop_the_others() {
        let root = tempfile::tempdir().unwrap();
        let (source, target) = (root.path().join("source"), root.path().join("target"));
        let project = Path::new("projects/-work-project");
        let [moved, other] = [(); 2].map(|()| project.join(format!("{}.jsonl", Uuid::new_v4())));
        for home in [&source, &target] {
            fs::create_dir_all(home.join(project)).unwrap();
        }
        fs::write(source.join(&moved), "one\n").unwrap();
        fs::write(source.join(&other), "other\n").unwrap();
        fs::write(target.join(&moved), "one\ntwo\n").unwrap();
        copy(&source, &target).unwrap();
        assert_eq!(fs::read(target.join(&moved)).unwrap(), b"one\ntwo\n");
        assert_eq!(fs::read(target.join(&other)).unwrap(), b"other\n");

        // Each account has something the other lacks.
        fs::remove_file(target.join(&other)).unwrap();
        fs::write(source.join(&moved), "one\nthree\n").unwrap();
        let refused = copy(&source, &target).unwrap_err();
        assert!(refused.contains("divergent"), "{refused}");
        assert!(!target.join(&other).exists());
        assert_eq!(fs::read(target.join(&moved)).unwrap(), b"one\ntwo\n");
        assert_eq!(fs::read(source.join(&moved)).unwrap(), b"one\nthree\n");
    }

    #[test]
    fn a_claude_chat_is_copied_with_what_is_kept_beside_it() {
        let root = tempfile::tempdir().unwrap();
        let (source, target) = (root.path().join("source"), root.path().join("target"));
        let chat = Path::new("projects/-work-project").join(Uuid::new_v4().to_string());
        let subagent = chat.join("subagents/agent-one.jsonl");
        fs::create_dir_all(source.join(&chat).join("subagents")).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join(&chat).with_extension("jsonl"), "one\n").unwrap();
        fs::write(source.join(&subagent), "help\n").unwrap();
        for _ in 0..2 {
            copy(&source, &target).unwrap();
            assert_eq!(fs::read(target.join(&subagent)).unwrap(), b"help\n");
        }
        // The subagent worked on where the chat went on.
        fs::write(target.join(&subagent), "help\nmore\n").unwrap();
        copy(&source, &target).unwrap();
        assert_eq!(fs::read(target.join(&subagent)).unwrap(), b"help\nmore\n");
        assert_eq!(fs::read(source.join(&subagent)).unwrap(), b"help\n");

        // A symbolic link beside the transcript is left out and reported.
        std::os::unix::fs::symlink(
            source.join(&subagent),
            source.join(&chat).join("subagents/agent-link.jsonl"),
        )
        .unwrap();
        let left_out = copy(&source, &target).unwrap();
        assert_eq!(
            left_out,
            vec![crate::account::remote::LeftOutFile {
                name: "subagents/agent-link.jsonl".into(),
                reason: crate::account::remote::LeftOutReason::Link,
            }]
        );
    }

    fn rollout(id: Uuid, message: &str) -> Vec<u8> {
        let metadata = serde_json::json!({
            "timestamp": "2026-11-27T10:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": id,
                "session_id": id,
                "timestamp": "2026-11-27T10:00:00Z",
                "cwd": "/var/tmp",
                "originator": "codex_cli_rs",
                "cli_version": "0.172.0",
                "source": "cli",
                "model_provider": "openai"
            }
        });
        let item = serde_json::json!({
            "timestamp": "2026-11-27T10:00:01Z",
            "type": "response_item",
            "payload": {
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": message}]
            }
        });
        format!("{metadata}\n{item}\n").into_bytes()
    }

    fn index_thread(home: &Path, id: Uuid, path: &Path, archived: bool) -> rusqlite::Connection {
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL, archived INTEGER NOT NULL, archived_at INTEGER);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, ?3, CASE WHEN ?3 THEN 1 END)",
            rusqlite::params![id.to_string(), path.to_str().unwrap(), archived],
        )
        .unwrap();
        db
    }

    #[test]
    fn codex_counts_compressed_and_archived_rollouts_preserving_paths_and_plain_precedence() {
        let root = tempfile::tempdir().unwrap();
        // The index names real paths, and macOS links its temporary folder.
        let accounts = root.path().canonicalize().unwrap();
        let source = accounts.join("source");
        let target = accounts.join("target");
        let day = Path::new("sessions/2026/11/27");
        let archive = Path::new("archived_sessions");
        for home in [&source, &target] {
            fs::create_dir_all(home.join(day)).unwrap();
            fs::create_dir(home.join(archive)).unwrap();
        }
        let active = Uuid::new_v4();
        let archived = Uuid::new_v4();
        let legacy = Uuid::new_v4();
        let active_plain = day.join(format!("rollout-2026-11-27T10-00-00-{active}.jsonl"));
        let active_path = active_plain.with_extension("jsonl.zst");
        let archived_path =
            archive.join(format!("rollout-2026-11-27T11-00-00-{archived}.jsonl.zst"));
        let legacy_path = Path::new("sessions")
            .join(format!("rollout-2026-11-27T09-00-00-backup_{legacy}.jsonl"));
        let active_bytes = rollout(active, "active");
        let archived_bytes = rollout(archived, "archived");
        let legacy_bytes = rollout(legacy, "legacy");
        let compress = |bytes: &[u8]| zstd::stream::encode_all(bytes, 3).unwrap();
        fs::write(source.join(&active_path), compress(&active_bytes)).unwrap();
        fs::write(source.join(&archived_path), compress(&archived_bytes)).unwrap();
        fs::write(source.join(&legacy_path), &legacy_bytes).unwrap();
        // Codex's state stores the original path after compression.
        let _index = index_thread(&source, active, &source.join(&active_plain), false);
        // A compressed sibling left by an interrupted transition must not win.
        fs::write(
            source.join(legacy_path.with_extension("jsonl.zst")),
            b"old sibling",
        )
        .unwrap();

        let inventory = Inventory::read(Provider::Codex, &source).unwrap();
        assert_eq!(inventory.count(), 3);
        let collision = target.join(archive).join(active_path.file_name().unwrap());
        fs::write(&collision, b"existing").unwrap();
        let destination = Inventory::read(Provider::Codex, &target).unwrap();
        assert!(
            matches!(inventory.stage_to(&destination), Err(error) if error.contains("different path"))
        );
        assert!(!target.join(&archived_path).exists());
        assert_eq!(fs::read(&collision).unwrap(), b"existing");
        fs::remove_file(&collision).unwrap();

        let destination = Inventory::read(Provider::Codex, &target).unwrap();
        for copy in inventory.stage_to(&destination).unwrap() {
            copy.commit(destination.home()).unwrap();
        }
        inventory.verify_published(&destination).unwrap();
        assert_eq!(
            fs::read(target.join(&active_path)).unwrap(),
            compress(&active_bytes)
        );
        assert_eq!(
            fs::read(target.join(&archived_path)).unwrap(),
            compress(&archived_bytes)
        );
        assert_eq!(fs::read(target.join(legacy_path)).unwrap(), legacy_bytes);
        assert!(!target.join(&active_plain).exists());
        assert!(!target.join("state_5.sqlite").exists());

        let destination = Inventory::read(Provider::Codex, &target).unwrap();
        for retry in inventory.stage_to(&destination).unwrap() {
            assert!(retry.temporary.is_none());
            retry.commit(destination.home()).unwrap();
        }

        fs::write(target.join(&active_plain), b"new shadow").unwrap();
        assert!(inventory.verify_published(&destination).is_err());

        let mut appended_frame = compress(&active_bytes);
        appended_frame.extend_from_slice(b"not a zstd frame");
        fs::remove_file(target.join(&active_plain)).unwrap();
        fs::write(target.join(&active_path), appended_frame).unwrap();
        let pending = || inventory.stage_to(&Inventory::read(Provider::Codex, &target).unwrap());
        assert!(
            matches!(pending(), Err(error) if error.contains("divergent conversation history"))
        );

        let mut continued = active_bytes.clone();
        continued.extend_from_slice(b"{\"type\":\"event_msg\"}\n");
        let recompressed = compress(&continued);

        for compressed_source in [true, false] {
            if !compressed_source {
                fs::write(source.join(&active_plain), &active_bytes).unwrap();
                fs::remove_file(source.join(&active_path)).unwrap();
            }
            fs::remove_file(target.join(&active_path)).unwrap();
            fs::write(target.join(&active_plain), &continued).unwrap();
            let original = Inventory::read(Provider::Codex, &source).unwrap();
            let destination = Inventory::read(Provider::Codex, &target).unwrap();
            let staged = original.stage_to(&destination).unwrap();

            // A delayed retry can race Codex recompressing the target.
            // Refuse instead of recreating plain history that hides its turns.
            fs::write(target.join(&active_path), &recompressed).unwrap();
            fs::remove_file(target.join(&active_plain)).unwrap();
            assert!(matches!(
                staged
                    .into_iter()
                    .try_for_each(|transcript| transcript.commit(destination.home()).map(|_| ())),
                Err(error) if error.contains("changed before it could be verified")
            ));
            assert!(!target.join(&active_plain).exists());
            assert_eq!(fs::read(target.join(&active_path)).unwrap(), recompressed);
        }
    }

    #[test]
    fn codex_refuses_revision_lineage_and_index_conflicts_before_publication() {
        let root = tempfile::tempdir().unwrap();
        // The index names real paths, and macOS links its temporary folder.
        let accounts = root.path().canonicalize().unwrap();
        let source = accounts.join("source");
        let target = accounts.join("target");
        let day = Path::new("sessions/2026/11/27");
        fs::create_dir_all(source.join(day)).unwrap();
        fs::create_dir(&target).unwrap();
        let id = Uuid::new_v4();
        let revision_id = Uuid::new_v4();
        let base = day.join(format!("rollout-2026-11-27T10-00-00-{id}.jsonl"));
        let revision = day.join(format!(
            "rollout-2026-11-27T11-00-00-{id}_{revision_id}.jsonl"
        ));
        fs::write(source.join(&base), rollout(id, "before revert")).unwrap();
        fs::write(source.join(&revision), rollout(id, "selected revision")).unwrap();
        let index = index_thread(&source, id, &source.join(&revision), false);
        let stage = || {
            let inventory = Inventory::read(Provider::Codex, &source).unwrap();
            assert_eq!(inventory.count(), 1);
            inventory.stage_to(&Inventory::read(Provider::Codex, &target).unwrap())
        };
        assert!(matches!(stage(), Err(error) if error.contains("separate rollout revision")));
        fs::remove_file(source.join(&revision)).unwrap();
        assert!(matches!(stage(), Err(error) if error.contains("index selects different history")));
        index.execute("DELETE FROM threads", []).unwrap();

        let conflict = target.join(&revision);
        let target_index = index_thread(&target, id, &conflict, false);
        assert!(matches!(stage(), Err(error) if error.contains("index selects different history")));
        target_index.execute("DELETE FROM threads", []).unwrap();

        let meta = serde_json::json!({
            "type": "session_meta",
            "payload": {
                "id": id, "history_mode": "paginated",
                "history_base": {"thread_id": revision_id, "end_ordinal_exclusive": 1,
                                 "end_byte_offset": 100}
            }
        });
        fs::write(source.join(&base), format!("{meta}\n")).unwrap();
        assert!(matches!(stage(), Err(error) if error.contains("depends on history")));
        assert!(!target.join("sessions").exists());
    }
    #[test]
    fn codex_refuses_a_configured_external_index_even_without_local_rollouts() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let config = toml::Table::from_iter([(
            "sqlite_home".into(),
            toml::Value::String(root.path().display().to_string()),
        )]);
        fs::write(
            source.join("config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
        let inventory = Inventory::read(Provider::Codex, &source).unwrap();
        assert_eq!(inventory.count(), 0);
        let target = Inventory::read(Provider::Codex, &target).unwrap();
        assert!(
            matches!(inventory.stage_to(&target), Err(error) if error.contains("SQLite directory outside"))
        );
    }
}
