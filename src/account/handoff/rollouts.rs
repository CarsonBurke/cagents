//! Whether what a Codex home keeps of a thread can go to another account.
//!
//! Codex usually appends a thread to one rollout. It writes another file when
//! the thread goes back to an earlier message, and only its own index says
//! which one counts. A branch holds just what came after its history split off,
//! and a rollout nobody uses may be compressed. Codex opens what it finds in
//! the other home without a word about anything missing, so whatever isn't
//! plainly the whole of a thread stays where it is.
use super::inventory::codex;
use crate::agent::codex_rollout_files;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Ends each refusal here, which comes before anything is closed or copied.
pub(super) fn stays(error: impl std::fmt::Display) -> String {
    let error = error.to_string();
    let error = error.trim_end_matches('.');
    format!("{error}; the conversation stays on its original account")
}

/// The rollout with all of thread `id`, relative to the `source` home, or
/// `None` where that has none. Refuses one that isn't all of it, or where the
/// `target` home keeps the thread in another file.
pub(super) fn whole(source: &Path, target: &Path, id: &str) -> Result<Option<PathBuf>, String> {
    let id = Uuid::parse_str(id).map_err(|error| error.to_string())?;
    let files = codex_rollout_files(source)?;
    let Some(rollout) = only_rollout(&files, id)? else {
        return Ok(None);
    };
    if !rollout.starts_with("sessions") {
        return Err("Codex archived this chat".into());
    }
    if codex_rollout_files(target)?
        .iter()
        .any(|file| keeps(file, id) && file != rollout)
    {
        return Err("The other account keeps this chat in a different file".into());
    }
    codex::check_metadata(&source.join(rollout), id)?;
    Ok(Some(rollout.to_owned()))
}

fn keeps(file: &Path, id: Uuid) -> bool {
    codex::identity(file).is_some_and(|(thread, _)| thread == id)
}

/// The one plain file that `files` keeps thread `id` in.
fn only_rollout(files: &[PathBuf], id: Uuid) -> Result<Option<&Path>, String> {
    let mut found = None;
    for file in files.iter().filter(|file| keeps(file, id)) {
        if codex::identity(file).is_some_and(|(_, revision)| revision) {
            return Err(
                "This chat went back to an earlier message in Codex, which keeps that in more than one file"
                    .into(),
            );
        }
        if codex::plain_sibling(file) != *file {
            return Err("Codex compressed the history of this chat".into());
        }
        if found.replace(file.as_path()).is_some() {
            return Err("Codex keeps more than one history of this chat".into());
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::super::{stage, stays};
    use crate::{
        agent::Provider,
        chat::{Launch, Session},
        model::{LaunchRecipe, TerminalId},
    };
    use std::{
        fs,
        path::{Path, PathBuf},
    };
    use uuid::Uuid;

    const DAY: &str = "sessions/2026/12/20";

    /// Two Codex homes, and a thread the first one keeps.
    struct Homes {
        directory: tempfile::TempDir,
        id: Uuid,
    }

    impl Homes {
        fn new() -> Self {
            let homes = Self {
                directory: tempfile::tempdir().unwrap(),
                id: Uuid::new_v4(),
            };
            for home in ["original", "alternate"] {
                fs::create_dir(homes.home(home)).unwrap();
            }
            homes.keep("original", &named(homes.id), homes.id, None);
            homes
        }

        fn home(&self, home: &str) -> PathBuf {
            self.directory.path().canonicalize().unwrap().join(home)
        }

        /// Writes thread `id` to `file` in `home`, and returns what it wrote.
        fn keep(
            &self,
            home: &str,
            file: &str,
            id: Uuid,
            base: Option<serde_json::Value>,
        ) -> Vec<u8> {
            let mut meta = serde_json::json!({
                "type": "session_meta",
                "payload": {"id": id, "history_mode": "paginated"}
            });
            if let Some(base) = base {
                meta["payload"]["history_base"] = base;
            }
            let bytes = format!("{meta}\n{{\"type\":\"event_msg\"}}\n").into_bytes();
            let path = self.home(home).join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, &bytes).unwrap();
            bytes
        }

        fn session(&self, home: &str) -> Session {
            Session {
                id: TerminalId::new(),
                owned_codex_listener: None,
                native_continuity: Default::default(),
                proof: None,
                terminal: None,
                launch: Launch {
                    provider: Provider::Codex,
                    session_id: Some(self.id.to_string()),
                    recipe: LaunchRecipe {
                        program: "codex".into(),
                        arguments: Vec::new(),
                        working_directory: self.directory.path().into(),
                        environment: [(
                            "CODEX_HOME".to_owned(),
                            self.home(home).to_str().unwrap().to_owned(),
                        )]
                        .into(),
                        unset_environment: Default::default(),
                    },
                    draft_model: None,
                },
            }
        }

        /// Every file in `home`, with what it holds.
        fn files(&self, home: &str) -> Vec<(PathBuf, Vec<u8>)> {
            fn read(directory: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
                for entry in fs::read_dir(directory).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        read(&path, files);
                    } else {
                        let bytes = fs::read(&path).unwrap();
                        files.push((path, bytes));
                    }
                }
            }
            let mut files = Vec::new();
            read(&self.home(home), &mut files);
            files.sort();
            files
        }

        /// The move is refused for good, for what `reason` says, and changes
        /// nothing in either home.
        #[track_caller]
        fn assert_stays(&self, reason: &str) {
            let before = [self.files("original"), self.files("alternate")];
            let (source, replacement) = (self.session("original"), self.session("alternate"));
            let refused = stays(&source, &replacement).expect("the history can't move");
            assert!(refused.contains(reason), "{refused}");
            assert!(refused.ends_with("; the conversation stays on its original account"));
            assert_eq!(stage(&source, &replacement).err(), Some(refused));
            assert_eq!([self.files("original"), self.files("alternate")], before);
        }

        #[track_caller]
        fn assert_moves(&self) {
            let (source, replacement) = (self.session("original"), self.session("alternate"));
            assert_eq!(stays(&source, &replacement), None);
            stage(&source, &replacement)
                .unwrap()
                .commit_after_close()
                .unwrap();
            let file = named(self.id);
            assert_eq!(
                fs::read(self.home("alternate").join(&file)).unwrap(),
                fs::read(self.home("original").join(&file)).unwrap()
            );
        }
    }

    fn named(id: Uuid) -> String {
        format!("{DAY}/rollout-2026-12-20T10-00-00-{id}.jsonl")
    }

    /// The file Codex goes on in after `thread/revert`, dated by that.
    fn reverted(id: Uuid) -> String {
        let revision = Uuid::new_v4();
        format!("sessions/2026/12/21/rollout-2026-12-21T09-00-00-{id}_{revision}.jsonl")
    }

    #[test]
    fn a_thread_in_one_plain_rollout_moves() {
        let homes = Homes::new();
        // Other threads and other files don't matter.
        let other = Uuid::new_v4();
        homes.keep("original", &named(other), other, None);
        homes.keep("original", &reverted(other), other, None);
        homes.keep(
            "alternate",
            &format!("{}.bak", named(homes.id)),
            other,
            None,
        );
        homes.assert_moves();
        // It is still the same file once both accounts have it.
        homes.assert_moves();
    }

    #[test]
    fn a_thread_that_went_back_stays_whichever_account_keeps_its_revision() {
        for home in ["original", "alternate"] {
            let homes = Homes::new();
            let file = reverted(homes.id);
            homes.keep(home, &file, homes.id, None);
            homes.assert_stays(if home == "original" {
                "went back to an earlier message"
            } else {
                "in a different file"
            });
            fs::remove_file(homes.home(home).join(file)).unwrap();
            homes.assert_moves();
        }
    }

    #[test]
    fn a_branch_without_the_history_it_split_off_from_stays() {
        let homes = Homes::new();
        let base = serde_json::json!({
            "thread_id": Uuid::new_v4(), "end_ordinal_exclusive": 2, "end_byte_offset": 100
        });
        homes.keep("original", &named(homes.id), homes.id, Some(base));
        homes.assert_stays("history");
    }

    #[test]
    fn a_compressed_or_archived_thread_stays() {
        let homes = Homes::new();
        let file = named(homes.id);
        let compressed = format!("{file}.zst");
        // Compressed beside the plain file, on either account, and alone.
        for home in ["original", "alternate"] {
            homes.keep(home, &compressed, homes.id, None);
            homes.assert_stays(if home == "original" {
                "compressed"
            } else {
                "in a different file"
            });
            fs::remove_file(homes.home(home).join(&compressed)).unwrap();
        }
        let original = homes.home("original");
        fs::rename(original.join(&file), original.join(&compressed)).unwrap();
        homes.assert_stays("compressed");

        let archived = file.replace(DAY, "archived_sessions");
        fs::create_dir(original.join("archived_sessions")).unwrap();
        fs::rename(original.join(&compressed), original.join(&archived)).unwrap();
        homes.assert_stays("archived");
    }

    #[test]
    fn a_thread_that_does_not_say_what_it_is_stays() {
        let homes = Homes::new();
        homes.keep("original", &named(homes.id), Uuid::new_v4(), None);
        homes.assert_stays("different thread");
        fs::write(homes.home("original").join(named(homes.id)), "{}\n").unwrap();
        homes.assert_stays("unsupported session metadata");
    }

    /// Its rollout may only not be written yet, so this can be tried again.
    #[test]
    fn a_thread_with_no_rollout_is_refused_but_not_for_good() {
        let homes = Homes::new();
        fs::remove_file(homes.home("original").join(named(homes.id))).unwrap();
        let (source, replacement) = (homes.session("original"), homes.session("alternate"));
        assert_eq!(stays(&source, &replacement), None);
        assert!(matches!(
            stage(&source, &replacement),
            Err(error) if error.contains("rollout is missing; the conversation stays")
        ));
    }
}
