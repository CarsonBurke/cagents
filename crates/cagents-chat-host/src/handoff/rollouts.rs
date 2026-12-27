//! Whether what a Codex home keeps of a thread can go to another account.
//!
//! Codex usually appends a thread to one rollout. It writes another file when
//! the thread goes back to an earlier message, and goes by its index to tell
//! which one counts. The other account has an index of its own, which may name an
//! older one, so such a thread stays where it is. A branch holds just what
//! came after its history split off, and names the rollout with the rest, which
//! goes along. Codex opens what it finds in the other home without a word about
//! anything missing, so what isn't plainly the whole of a thread stays too.
use super::inventory::codex;
use crate::agent::{CodexHistoryBase, codex_rollout_files};
use std::{
    io,
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// The most rollouts, and bytes of them, that are copied for one branch.
const BASES: usize = 32;
const BASE_BYTES: u64 = 1024 * 1024 * 1024;

/// Ends each refusal here, which comes before anything is closed or copied.
pub(super) fn stays(error: impl std::fmt::Display) -> String {
    let error = error.to_string();
    let error = error.trim_end_matches('.');
    format!("{error}; the conversation stays on its original account")
}

fn refused(reason: impl Into<String>) -> io::Error {
    io::Error::other(reason.into())
}

/// Whether `error` came from the system as a file was read or opened, which
/// can pass, rather than being for what the files hold.
pub(super) fn unreadable(error: &io::Error) -> bool {
    error.raw_os_error().is_some()
}

/// The rollouts a thread's history is in, as they are read and as they are to
/// be on the other account.
pub(super) struct Lineage {
    /// The thread's own.
    pub(super) rollout: PathBuf,
    /// Those it was branched from, the one it goes on from first.
    pub(super) bases: Vec<Base>,
}

/// The part of a rollout that a branch goes on from.
pub(super) struct Base {
    pub(super) source: PathBuf,
    pub(super) destination: PathBuf,
    /// Where that part ends, in bytes.
    pub(super) length: u64,
}

/// The rollouts with all of thread `id` in the `source` home, or `None` where
/// that has none of its own. Refuses where they may not be all of it, or where
/// the `target` home keeps one in another file. An error of the system's own
/// ([`unreadable`]) is no such refusal.
pub(super) fn lineage(source: &Path, target: &Path, id: &str) -> io::Result<Option<Lineage>> {
    let id = Uuid::parse_str(id).map_err(io::Error::other)?;
    let files = codex_rollout_files(source)?;
    let others = codex_rollout_files(target)?;
    let whose = "This chat";
    let Some(rollout) = only_rollout(&files, &others, id, whose)? else {
        return Ok(None);
    };
    if !rollout.starts_with("sessions") {
        return Err(refused(format!("{whose} was archived by Codex")));
    }
    let rollout = source.join(rollout);
    let mut next = codex::metadata(&rollout, id)?.history_base;
    let whose = "The chat this one was branched from";
    let mut bases = Vec::new();
    let mut seen = vec![id];
    let mut bytes = 0_u64;
    while let Some(position) = next {
        let CodexHistoryBase {
            rollout: id,
            end_ordinal_exclusive: records,
            end_byte_offset: length,
        } = position;
        // This is the ID of the rollout's thread too, unless that went back to
        // an earlier message.
        let id = Uuid::parse_str(&id).map_err(|_| {
            refused("Codex says where this chat was branched in a way cagents can't read")
        })?;
        bytes = bytes.saturating_add(length);
        if bases.len() == BASES || bytes > BASE_BYTES {
            return Err(refused(
                "This chat was branched from too much history to copy",
            ));
        }
        // Each rollout begins with what it is, which a branch never leaves out.
        if seen.contains(&id) || records == 0 || length == 0 {
            return Err(refused(
                "Codex's record of where this chat was branched is damaged",
            ));
        }
        let file = only_rollout(&files, &others, id, whose)?
            .ok_or_else(|| refused(format!("{whose} isn't saved on this account")))?;
        let base = Base {
            source: source.join(file),
            destination: target.join(file),
            length,
        };
        let meta = codex::metadata(&base.source, id)?;
        if !meta.paginated() {
            return Err(refused(format!(
                "{whose} is in a format it can't be branched from"
            )));
        }
        bases.push(base);
        seen.push(id);
        next = meta.history_base;
    }
    Ok(Some(Lineage { rollout, bases }))
}

/// The `files` with thread `id`, or with the rollout `id` that a thread went on
/// in after it went back. Codex reads a plain file rather than the compressed
/// one beside it, so that one doesn't count.
fn kept(files: &[PathBuf], id: Uuid) -> impl Iterator<Item = &Path> {
    let rollout = format!("_{id}.");
    files.iter().map(PathBuf::as_path).filter(move |file| {
        let named = codex::identity(file).is_some_and(|(thread, revision)| {
            thread == id
                || revision
                    && file
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.contains(&rollout))
        });
        let plain = codex::plain_sibling(file);
        named && (plain == **file || !files.contains(&plain))
    })
}

/// The one plain file that `files` keeps thread `id` in, where `others`, the
/// other account's, have it in no different one. `whose` it is starts what a
/// refusal says.
fn only_rollout<'a>(
    files: &'a [PathBuf],
    others: &[PathBuf],
    id: Uuid,
    whose: &str,
) -> io::Result<Option<&'a Path>> {
    let mut found = None;
    for file in kept(files, id) {
        if codex::identity(file).is_some_and(|(_, revision)| revision) {
            return Err(refused(format!(
                "{whose} went back to an earlier message in Codex, which keeps that in more than one file"
            )));
        }
        if codex::plain_sibling(file) != *file {
            return Err(refused(format!("{whose} was compressed by Codex")));
        }
        if found.replace(file).is_some() {
            return Err(refused(format!(
                "{whose} has more than one history in Codex"
            )));
        }
    }
    if let Some(found) = found
        && kept(others, id).any(|file| file != found)
    {
        return Err(refused(format!(
            "{whose} is in a different file on the other account"
        )));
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
                        environment: [
                            (
                                "HOME".to_owned(),
                                self.directory.path().to_str().unwrap().to_owned(),
                            ),
                            (
                                "CODEX_HOME".to_owned(),
                                self.home(home).to_str().unwrap().to_owned(),
                            ),
                        ]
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

    fn position(id: Uuid, length: usize) -> serde_json::Value {
        serde_json::json!({
            "thread_id": id, "end_ordinal_exclusive": 2, "end_byte_offset": length
        })
    }

    /// A thread branched from one that was itself branched from the first.
    struct Branch {
        homes: Homes,
        first: Uuid,
        second: Uuid,
        /// What the branches go on from, of each.
        parts: [Vec<u8>; 2],
    }

    impl Branch {
        fn new() -> Self {
            let homes = Homes::new();
            let [first, second] = [Uuid::new_v4(), Uuid::new_v4()];
            let part = homes.keep("original", &named(first), first, None);
            let base = Some(position(first, part.len()));
            let parts = [part, homes.keep("original", &named(second), second, base)];
            let base = Some(position(second, parts[1].len()));
            homes.keep("original", &named(homes.id), homes.id, base);
            // Both went on after they were branched from.
            for id in [first, second] {
                let path = homes.home("original").join(named(id));
                let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
                std::io::Write::write_all(&mut file, b"{\"type\":\"later\"}\n").unwrap();
            }
            Self {
                homes,
                first,
                second,
                parts,
            }
        }

        fn kept(&self, home: &str, id: Uuid) -> PathBuf {
            self.homes.home(home).join(named(id))
        }
    }

    #[test]
    fn a_branch_takes_along_what_it_goes_on_from() {
        let branch = Branch::new();
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .append(true)
            .open(branch.kept("original", branch.first))
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();
        let before = branch.homes.files("original");
        branch.homes.assert_moves();
        assert_eq!(branch.homes.files("original"), before);
        assert_eq!(branch.homes.files("alternate").len(), 3);
        for (id, part) in [branch.first, branch.second].into_iter().zip(&branch.parts) {
            assert_eq!(&fs::read(branch.kept("alternate", id)).unwrap(), part);
        }
        // The copy doesn't pass for a newer chat than the one it is of.
        let changed = |home| {
            fs::metadata(branch.kept(home, branch.first))
                .unwrap()
                .modified()
                .unwrap()
        };
        assert_eq!(changed("alternate"), changed("original"));
        branch.homes.assert_moves();
    }

    #[test]
    fn a_branch_leaves_what_the_other_account_has_of_its_base_alone() {
        let branch = Branch::new();
        let kept = branch.kept("alternate", branch.first);
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        // It went on there by itself, after the part the branch needs.
        let longer = [branch.parts[0].as_slice(), b"{\"type\":\"elsewhere\"}\n"].concat();
        fs::write(&kept, &longer).unwrap();
        branch.homes.assert_moves();
        assert_eq!(fs::read(&kept).unwrap(), longer);

        fs::write(&kept, &branch.parts[0][..20]).unwrap();
        branch.homes.assert_stays("only an earlier part");
        fs::write(&kept, "{\"type\":\"another\"}\n").unwrap();
        branch.homes.assert_stays("divergent conversation history");
        fs::remove_file(&kept).unwrap();
        branch
            .homes
            .keep("alternate", &reverted(branch.first), branch.first, None);
        branch.homes.assert_stays("in a different file");
    }

    #[test]
    fn a_branch_whose_base_is_not_plainly_there_stays() {
        let branch = Branch::new();
        let homes = &branch.homes;
        let first = branch.kept("original", branch.first);
        let whole = fs::read(&first).unwrap();

        homes.keep("original", &reverted(branch.first), branch.first, None);
        homes.assert_stays("went back to an earlier message");
        fs::remove_dir_all(homes.home("original").join("sessions/2026/12/21")).unwrap();

        let compressed = first.with_extension("jsonl.zst");
        fs::rename(&first, &compressed).unwrap();
        homes.assert_stays("compressed");
        fs::remove_file(compressed).unwrap();
        homes.assert_stays("isn't saved on this account");

        // A link could lead anywhere.
        let outside = homes.directory.path().join("outside.jsonl");
        fs::write(&outside, &whole).unwrap();
        std::os::unix::fs::symlink(&outside, &first).unwrap();
        homes.assert_stays("isn't saved on this account");
        fs::remove_file(&first).unwrap();

        // Cut short of the branch.
        fs::write(&first, &whole[..branch.parts[0].len() - 2]).unwrap();
        homes.assert_stays("doesn't reach as far as the branch");

        let legacy = serde_json::json!({
            "type": "session_meta", "payload": {"id": branch.first}
        });
        fs::write(&first, format!("{legacy}\n")).unwrap();
        homes.assert_stays("format it can't be branched from");
        // It goes on from the thread that goes on from it.
        let circle = Some(position(branch.second, 10));
        homes.keep("original", &named(branch.first), branch.first, circle);
        homes.assert_stays("is damaged");
    }

    #[test]
    fn a_branch_that_says_where_it_began_in_no_known_way_or_too_far_back_stays() {
        let homes = Homes::new();
        let file = named(homes.id);
        let unknown = serde_json::json!({"rollout": Uuid::new_v4()});
        homes.keep("original", &file, homes.id, Some(unknown));
        homes.assert_stays("unsupported session metadata");
        let unnamed = serde_json::json!({
            "thread_id": "the first", "end_ordinal_exclusive": 2, "end_byte_offset": 10
        });
        homes.keep("original", &file, homes.id, Some(unnamed));
        homes.assert_stays("in a way cagents can't read");

        let huge = position(Uuid::new_v4(), usize::MAX);
        homes.keep("original", &file, homes.id, Some(huge));
        homes.assert_stays("too much history");

        let ids: Vec<_> = (0..=super::BASES).map(|_| Uuid::new_v4()).collect();
        homes.keep("original", &file, homes.id, Some(position(ids[0], 1)));
        for (at, id) in ids.iter().enumerate() {
            let base = ids.get(at + 1).map(|next| position(*next, 1));
            homes.keep("original", &named(*id), *id, base);
        }
        homes.assert_stays("too much history");
    }

    #[test]
    fn a_compressed_or_archived_thread_stays() {
        let homes = Homes::new();
        let file = named(homes.id);
        let compressed = format!("{file}.zst");
        homes.keep("alternate", &compressed, homes.id, None);
        homes.assert_stays("in a different file");
        fs::remove_file(homes.home("alternate").join(&compressed)).unwrap();
        // One left beside the plain file doesn't count, on either account.
        homes.keep("original", &compressed, homes.id, None);
        homes.assert_moves();
        homes.keep("alternate", &compressed, homes.id, None);
        homes.assert_moves();
        fs::remove_dir_all(homes.home("alternate").join("sessions")).unwrap();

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

    /// An archive kept on another disk, or one that can't be read, holds up no
    /// chat that needs nothing from it.
    #[test]
    fn an_archive_elsewhere_or_unreadable_keeps_only_what_is_in_it() {
        for home in ["original", "alternate"] {
            let homes = Homes::new();
            let archive = homes.home(home).join("archived_sessions");
            let elsewhere = homes.home("elsewhere");
            std::os::unix::fs::symlink(&elsewhere, &archive).unwrap();
            homes.assert_moves();

            fs::create_dir(&elsewhere).unwrap();
            let other = Uuid::new_v4();
            let archived = named(other).replace(DAY, "archived_sessions");
            homes.keep(home, &archived, other, None);
            homes.assert_moves();
            // It is looked through all the same.
            let archived = named(homes.id).replace(DAY, "archived_sessions");
            homes.keep(home, &archived, homes.id, None);
            homes.assert_stays(if home == "original" {
                "more than one history"
            } else {
                "in a different file"
            });

            fs::remove_file(&archive).unwrap();
            fs::write(&archive, "not a directory").unwrap();
            homes.assert_moves();
        }
    }

    #[test]
    fn a_branch_takes_along_an_archived_base() {
        let branch = Branch::new();
        let homes = &branch.homes;
        let original = homes.home("original");
        let archived = named(branch.first).replace(DAY, "archived_sessions");
        fs::create_dir(original.join("archived_sessions")).unwrap();
        fs::rename(
            branch.kept("original", branch.first),
            original.join(&archived),
        )
        .unwrap();
        homes.assert_moves();
        assert_eq!(
            fs::read(homes.home("alternate").join(&archived)).unwrap(),
            branch.parts[0]
        );

        // Listed through a link, but not opened through it.
        let elsewhere = homes.home("elsewhere");
        fs::rename(original.join("archived_sessions"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, original.join("archived_sessions")).unwrap();
        homes.assert_stays("symbolic links are not allowed");
    }

    /// The branch then names the file the thread went on in, not the thread.
    #[test]
    fn a_branch_of_a_thread_that_went_back_says_so() {
        let homes = Homes::new();
        let [thread, revision] = [Uuid::new_v4(), Uuid::new_v4()];
        let file = format!("{DAY}/rollout-2026-12-20T09-00-00-{thread}_{revision}.jsonl");
        let length = homes.keep("original", &file, thread, None).len();
        let base = Some(position(revision, length));
        homes.keep("original", &named(homes.id), homes.id, base);
        homes.assert_stays("went back to an earlier message");
    }

    /// A file where a folder should be gives the system's own error, as a disk
    /// that is away for a moment does.
    #[test]
    fn a_home_that_cannot_be_read_now_is_refused_but_not_for_good() {
        let branch = Branch::new();
        let homes = &branch.homes;
        let (source, replacement) = (homes.session("original"), homes.session("alternate"));
        // The first can't be searched, and the second only not opened in.
        for blocked in ["sessions", "sessions/2026"] {
            let blocked = homes.home("alternate").join(blocked);
            fs::create_dir_all(blocked.parent().unwrap()).unwrap();
            fs::write(&blocked, "").unwrap();
            assert_eq!(stays(&source, &replacement), None);
            assert!(stage(&source, &replacement).is_err());
            fs::remove_file(blocked).unwrap();
        }
        homes.assert_moves();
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
