//! Going on with a chat whose worktree was removed.
//!
//! Deleting a worktree keeps its branch, and a provider finds a conversation
//! by the folder it ran in. So the worktree is made again in that folder, on
//! that branch, in the dialog that makes every worktree, and the chat goes on
//! once it is there. The chat travels with the request, so one that is
//! cancelled, refused or dropped on the way takes it along.

use super::*;
use crate::repository::{left_of, may_be_disconnected};

/// A chat to go on with once the worktree it ran in is made again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturningChat {
    card: CardId,
    title: String,
    session: chat::Session,
    /// Whether `card` is open, reading the chat's saved history.
    reader: bool,
    branch: LastBranch,
    /// Whether that branch was given other commits after the chat last ran,
    /// `None` on a device, whose files aren't here to tell.
    moved: Option<bool>,
}

/// The branch a chat was on, by what says so, the best source first.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LastBranch {
    /// Git's record of the worktree, which outlives a folder deleted without
    /// Git, says so.
    Recorded(String),
    /// Git's record says that it was on none.
    Detached,
    /// This window listed the worktree on it.
    Listed(String),
    /// The chat's transcript names it: Claude's with each message, Codex's
    /// only where the chat began.
    Transcript(String),
    /// The transcript says that it was on none.
    TranscriptDetached,
    Unknown,
}

impl LastBranch {
    fn transcript(branch: Option<String>) -> Self {
        match branch {
            // What Claude calls a checkout on no branch.
            Some(branch) if branch == "HEAD" => Self::TranscriptDetached,
            Some(branch) => Self::Transcript(branch),
            None => Self::Unknown,
        }
    }

    fn name(&self) -> Option<&str> {
        match self {
            Self::Recorded(branch) | Self::Listed(branch) | Self::Transcript(branch) => {
                Some(branch)
            }
            Self::Detached | Self::TranscriptDetached | Self::Unknown => None,
        }
    }
}

impl ReturningChat {
    /// Whether `branch` is the one the chat is thought to have been on.
    pub(in crate::app) fn was_on(&self, branch: &str) -> bool {
        self.branch.name() == Some(branch)
    }

    /// What to know before the chat goes on with `branch` in its worktree:
    /// how sure it is that this was its branch, and what may differ since.
    pub(in crate::app) fn caveats(&self, branch: &str) -> Vec<String> {
        let mut said = Vec::new();
        if matches!(self.branch, LastBranch::Recorded(_) | LastBranch::Detached) {
            said.push(
                "Git still has a record of this worktree. If its folder is on a disk that isn't connected, cancel and connect the disk instead."
                    .to_owned(),
            );
        }
        let branch = branch.trim();
        match &self.branch {
            LastBranch::Unknown => said.push(
                "Nothing recorded which branch this chat was on. Enter its name to go on.".into(),
            ),
            LastBranch::Detached | LastBranch::TranscriptDetached => said.push(
                "This chat's worktree was on no branch. Enter the branch to go on with.".into(),
            ),
            LastBranch::Transcript(_) if self.was_on(branch) => {
                said.push(if self.session.launch.provider == Provider::Codex {
                    format!("This chat started on {branch} and may have moved to another branch since.")
                } else {
                    format!("This chat last wrote that it was on {branch}, and may have moved to another branch since.")
                });
            }
            _ => {}
        }
        if self.was_on(branch) {
            match self.moved {
                Some(true) => said.push(format!(
                    "{branch} has changed since this chat last ran, so its files may not be as the chat left them."
                )),
                None => said.push(format!(
                    "Whether {branch} has changed since this chat last ran can't be checked from this window."
                )),
                Some(false) => {}
            }
        }
        said
    }
}

/// A removed worktree, with what is known about it, to make again.
#[derive(Debug, Clone)]
pub struct GoneWorktree {
    project: ProjectId,
    repository: PathBuf,
    root: PathBuf,
    chat: ReturningChat,
}

impl Cagents {
    /// The project's worktree `directory` was in, going by what this window
    /// has listed and by where worktrees are kept. A folder deeper in there
    /// that no listing named could belong to any of them, so it has none.
    /// Reads no files.
    pub(super) fn worktree_once_at<'a>(
        &'a self,
        directory: &'a Path,
    ) -> Option<(&'a sidebar::SidebarProject, &'a Path)> {
        let project = self
            .resume_project(directory)
            .filter(|project| project.kind == crate::model::ProjectKind::Git)?;
        let main = project.folder();
        let root = directory
            .ancestors()
            .take_while(|ancestor| *ancestor != main)
            .find(|ancestor| {
                self.known_worktree_roots.contains(ancestor)
                    || self.channel_ui.known_branches.contains_key(*ancestor)
            })
            .or_else(|| {
                directory
                    .parent()
                    .is_some_and(|parent| parent == main.join(".worktrees"))
                    .then_some(directory)
            })?;
        Some((project, root))
    }

    /// Whether `directory`, which is missing, was a project's worktree, or in
    /// one that the project no longer lists. Reads no files.
    pub(super) fn worktree_was_removed(&self, directory: &Path) -> bool {
        self.worktree_once_at(directory)
            .is_some_and(|(project, root)| directory == root || !lists(project, root))
    }

    /// Offers to make the worktree `session` ran in again and go on with it
    /// there, or says why that can't be done yet. `None` when its folder
    /// wasn't a project's worktree, or the worktree is there. Only for a chat
    /// whose folder was found missing, by the device itself where it runs on
    /// one.
    pub(in crate::app) fn offer_gone_worktree(
        &self,
        card: CardId,
        title: String,
        session: &chat::Session,
        reader: bool,
    ) -> Option<Result<Task<Message>, String>> {
        let directory = &session.launch.recipe.working_directory;
        let (project, root) = self.worktree_once_at(directory)?;
        let listed = self.channel_ui.known_branches.get(root).cloned();
        let remote = crate::device::is_remote();
        if remote {
            if !gone_on_device(project, root, directory) {
                return None;
            }
        } else {
            if !worktree_ui::worktree_is_missing(root) {
                return None;
            }
            if let Some(refusal) = may_be_elsewhere(&project.repository, root) {
                return Some(Err(refusal));
            }
        }
        let recorded = remote.then(|| listed_branch(project, root)).flatten();
        let branch = match (recorded, listed) {
            (Some(recorded), _) => recorded,
            (None, Some(branch)) => LastBranch::Listed(branch),
            // Read before the picker closes: a device's transcripts aren't here.
            (None, None) => LastBranch::transcript(
                self.resume_ui
                    .rows
                    .iter()
                    .find(|row| row.card == card)
                    .and_then(|row| row.summary.as_ref()?.branch.clone()),
            ),
        };
        let mut found = GoneWorktree {
            project: project.id,
            repository: project.repository.clone(),
            root: root.to_path_buf(),
            chat: ReturningChat {
                card,
                title,
                session: session.clone(),
                reader,
                branch,
                moved: None,
            },
        };
        if remote {
            return Some(Ok(cosmic::task::message(Message::ResumeConversation(
                Action::WorktreeGone(Box::new(found)),
            ))));
        }
        let (repository, root) = (found.repository.clone(), found.root.clone());
        let (launch, known) = (session.launch.clone(), found.chat.branch.clone());
        Some(Ok(cosmic::task::future(async move {
            let read = tokio::task::spawn_blocking(move || {
                last_branch(&repository, &root, &launch, known)
            })
            .await;
            if let Ok((branch, moved)) = read {
                (found.chat.branch, found.chat.moved) = (branch, Some(moved));
            }
            Message::ResumeConversation(Action::WorktreeGone(Box::new(found)))
        })))
    }

    /// Opens the dialog that makes `gone` again.
    pub(super) fn open_gone_worktree(&mut self, gone: GoneWorktree) -> Task<Message> {
        // Another device's projects came up meanwhile.
        if self.sidebar_model.project(gone.project).is_none() {
            return Task::none();
        }
        if self.modal_beside_resume_is_open() {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "Close the open dialog, then resume the chat again.",
            ));
            return Task::none();
        }
        if self.resume_ui.open {
            self.close_resume();
        }
        self.open_worktree_dialog(
            gone.project,
            gone.repository,
            WorktreeDraft {
                branch: gone.chat.branch.name().unwrap_or_default().to_owned(),
                destination: gone.root.display().to_string(),
                recreates: Some(folder_name(&gone.root)),
                resumes: Some(gone.chat),
                ..WorktreeDraft::default()
            },
            None,
        )
    }

    /// Opens the worktree just created at `path`: with the chat it `resumes`,
    /// or else with the pane a new one starts with.
    pub(in crate::app) fn enter_created_worktree(
        &mut self,
        path: PathBuf,
        resumes: Option<Box<ReturningChat>>,
    ) -> Task<Message> {
        let arrived = self.arrive_in_created_worktree(&path);
        Task::batch([self.show_created_worktree(path, resumes), arrived])
    }

    fn show_created_worktree(
        &mut self,
        path: PathBuf,
        resumes: Option<Box<ReturningChat>>,
    ) -> Task<Message> {
        let Some(chat) = resumes.map(|chat| *chat) else {
            return self.open_checkout(path, true, DurableChange::Content).1;
        };
        self.resume_ui
            .missing
            .retain(|directory| !directory.starts_with(&path));
        if !chat.reader {
            return self.resume_saved_conversation(SavedConversation {
                card: chat.card,
                title: chat.title,
                session: chat.session,
                open: false,
                updated_at_unix_ms: 0,
            });
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&chat.card) else {
            // Its pane was closed meanwhile.
            return self.open_checkout(path, true, DurableChange::Content).1;
        };
        let target = runtime.target;
        let (_, shown) = self.reveal_conversation_card(chat.card, &chat.session);
        let resumed = self.handle_chat_ui(chat_ui::Action::ResumeSaved(target));
        Task::batch([shown, resumed])
    }
}

/// Whether `project` lists a worktree at `root`.
fn lists(project: &sidebar::SidebarProject, root: &Path) -> bool {
    project.worktrees.iter().any(|row| row.path == root)
}

/// Whether the worktree at `root` is gone from a device that reported
/// `directory`, in there, missing. Git still lists one that was deleted without
/// it, so of a folder within only the list can say.
fn gone_on_device(project: &sidebar::SidebarProject, root: &Path, directory: &Path) -> bool {
    directory == root || read_without(project, root)
}

/// What the device's list, which it reads from Git's records, says the
/// worktree at `root` was on.
fn listed_branch(project: &sidebar::SidebarProject, root: &Path) -> Option<LastBranch> {
    let row = project.worktrees.iter().find(|row| row.path == root)?;
    if row.detached {
        return Some(LastBranch::Detached);
    }
    let branch = row.branch.as_deref()?;
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    Some(LastBranch::Recorded(branch.to_owned()))
}

/// Whether the device's worktrees were read to the end and `root` is none of
/// them. A list still empty, or left from before, doesn't say.
fn read_without(project: &sidebar::SidebarProject, root: &Path) -> bool {
    !project.worktrees.is_empty()
        && !project.reloading
        && project.unreachable.is_none()
        && project.awaiting.is_none()
        && !lists(project, root)
}

/// Why the worktree at `root` of `repository` is not taken for deleted: on a
/// disk that isn't connected it looks the same.
fn may_be_elsewhere(repository: &Path, root: &Path) -> Option<String> {
    let parent = root.parent()?;
    let record = crate::workspace_model::registered_linked_worktree(repository, root);
    let Some(left) = left_of(parent, repository) else {
        let parent = parent.display();
        let (start, there) = if record.is_some() {
            (
                "Git still has a record of this chat's worktree, but the",
                "is",
            )
        } else {
            ("The", "may be")
        };
        return Some(format!(
            "{start} folder {parent}, which held it, can't be found. If it is on a disk that isn't connected, the worktree {there} still there: connect the disk, then resume the chat again. If you deleted {parent}, make it again as an empty folder, then resume the chat again."
        ));
    };
    // Git dropped the record of one removed with it.
    let record = record?;
    may_be_disconnected(root, repository, &record).then(|| {
        format!(
            "Git still has a record of this chat's worktree, and {left} hasn't changed since the worktree was made, so it may not have been deleted. If it is on a disk that isn't connected, connect the disk, then resume the chat again. If it is gone for good, run `git worktree remove {root}` in the project, then resume the chat again. That drops what only Git's record of it holds, such as staged changes or commits on no branch.",
            left = left.display(),
            root = crate::process::shell_quote(&root.to_string_lossy()),
        )
    })
}

/// The branch a removed worktree was on, and whether it has moved since the
/// chat of `launch` last wrote its transcript. `known` is what this window
/// says, which Git's own record outranks and the transcript only fills in for.
fn last_branch(
    repository: &Path,
    root: &Path,
    launch: &chat::Launch,
    known: LastBranch,
) -> (LastBranch, bool) {
    let transcript = crate::agent::native_history_path(launch);
    let branch = match (recorded_branch(repository, root), known) {
        (Some(recorded), _) => recorded,
        (None, listed @ LastBranch::Listed(_)) => listed,
        (None, known) => transcript
            .as_deref()
            .and_then(|transcript| {
                let read = scan::scan(launch.provider, transcript, None, &AtomicBool::new(false))?;
                Some(LastBranch::transcript(read.summary()?.branch.clone()))
            })
            .unwrap_or(known),
    };
    let moved = branch
        .name()
        .zip(transcript.as_deref())
        .and_then(|(branch, transcript)| {
            let last_ran = std::fs::metadata(transcript).ok()?.modified().ok()?;
            let last_ran = last_ran.duration_since(std::time::UNIX_EPOCH).ok()?;
            Some(last_moved(repository, branch)? > last_ran.as_secs())
        });
    (branch, moved.unwrap_or(false))
}

/// What Git's record of the worktree at `root`, kept while its folder went
/// without Git, says it was on.
fn recorded_branch(repository: &Path, root: &Path) -> Option<LastBranch> {
    let record = crate::workspace_model::registered_linked_worktree(repository, root)?;
    let head = std::fs::read_to_string(record.join("HEAD")).ok()?;
    match head.trim_end().strip_prefix("ref: ") {
        // Reftable keeps it elsewhere, and leaves a name no branch can have.
        Some(name) => name
            .strip_prefix("refs/heads/")
            .filter(|branch| *branch != ".invalid")
            .map(|branch| LastBranch::Recorded(branch.to_owned())),
        None => Some(LastBranch::Detached),
    }
}

/// When `branch` last came to name another commit, in Unix seconds, where Git
/// keeps a log of it.
fn last_moved(repository: &Path, branch: &str) -> Option<u64> {
    let log = std::fs::read(repository.join("logs/refs/heads").join(branch)).ok()?;
    let log = String::from_utf8_lossy(&log);
    // `<old> <new> <name> <email> <seconds> <zone>`, then a tab and the reason.
    let entry = log.lines().last()?.split('\t').next()?;
    entry.rsplit(' ').nth(1)?.parse().ok()
}

#[cfg(test)]
impl ReturningChat {
    /// A Claude chat that ran on `branch`, as this window listed it, or on one
    /// that nothing recorded.
    pub(in crate::app) fn for_test(branch: Option<&str>) -> Self {
        let session = chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            "/repo/.worktrees/one".into(),
            &Account::system(Provider::Claude),
        )
        .unwrap();
        Self {
            card: CardId::new(),
            title: "Fix the login".into(),
            session,
            reader: false,
            branch: branch.map_or(LastBranch::Unknown, |branch| {
                LastBranch::Listed(branch.to_owned())
            }),
            moved: Some(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "f0e49307-af96-4edd-b23f-60b185fe4fea";

    /// A chat that ran in `/gone/topic`, with its account and its project's
    /// Git directory under `home`.
    fn launch(home: &Path) -> chat::Launch {
        let mut launch = ReturningChat::for_test(None).session.launch;
        launch.recipe.working_directory = "/gone/topic".into();
        launch.session_id = Some(ID.into());
        launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            home.join("claude").display().to_string(),
        );
        launch
    }

    /// Has the chat's transcript say it was on `branch`.
    fn says(home: &Path, branch: &str) {
        let folder = home.join("claude/projects/-gone-topic");
        std::fs::create_dir_all(&folder).unwrap();
        let record = serde_json::json!({
            "type": "user",
            "sessionId": ID,
            "cwd": "/gone/topic",
            "gitBranch": branch,
            "message": {"content": "Fix the login"},
        });
        std::fs::write(folder.join(format!("{ID}.jsonl")), format!("{record}\n")).unwrap();
    }

    fn named(branch: &str) -> String {
        branch.to_owned()
    }

    /// Git's record of the worktree says best which branch it was on, or that
    /// it was on none; then what this window listed; then the transcript.
    #[test]
    fn the_surest_source_says_which_branch_it_was() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let (repository, root) = (home.join("repo.git"), Path::new("/gone/topic"));
        let launch = launch(&home);
        let last = |known: LastBranch| last_branch(&repository, root, &launch, known).0;
        let listed = || LastBranch::Listed(named("listed"));
        assert_eq!(last(LastBranch::Unknown), LastBranch::Unknown);

        says(&home, "HEAD");
        assert_eq!(last(LastBranch::Unknown), LastBranch::TranscriptDetached);
        says(&home, "said");
        assert_eq!(
            last(LastBranch::Unknown),
            LastBranch::Transcript(named("said"))
        );
        assert_eq!(last(listed()), listed());

        let record = repository.join("worktrees/topic");
        std::fs::create_dir_all(&record).unwrap();
        std::fs::write(record.join("gitdir"), "/gone/topic/.git\n").unwrap();
        let head = |head: &str| std::fs::write(record.join("HEAD"), format!("{head}\n")).unwrap();
        head("ref: refs/heads/recorded");
        assert_eq!(last(listed()), LastBranch::Recorded(named("recorded")));
        head(&"a".repeat(40));
        assert_eq!(last(listed()), LastBranch::Detached);
        head("ref: refs/heads/.invalid");
        assert_eq!(last(listed()), listed(), "a reftable's stand-in is no name");
    }

    /// A device whose worktrees aren't read, or not anew, says nothing of one
    /// that isn't among them.
    #[test]
    fn only_a_finished_read_says_a_devices_worktree_is_gone() {
        let row = |path: &str| {
            sidebar::SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                path.into(),
                None,
                false,
                false,
                None,
                None,
                None,
            )
        };
        let project = |rows| {
            sidebar::SidebarProject::new(
                ProjectId::new(),
                RepositoryId::new(),
                "project".into(),
                "/repo".into(),
                rows,
                Vec::new(),
            )
        };
        let root = Path::new("/repo/.worktrees/topic");
        assert!(!read_without(&project(Vec::new()), root));
        let mut read = project(vec![row("/repo")]);
        assert!(read_without(&read, root));
        read.reloading = true;
        assert!(!read_without(&read, root));
        read.reloading = false;
        read.unreachable = Some("The device is away".into());
        assert!(!read_without(&read, root));
        let mut listed = project(vec![row("/repo"), row("/repo/.worktrees/topic")]);
        assert!(!read_without(&listed, root));

        // Deleted without Git it is still listed, but its own folder is gone.
        assert!(gone_on_device(&listed, root, root));
        assert!(!gone_on_device(&listed, root, &root.join("src")));
        assert_eq!(listed_branch(&listed, root), None);
        for row in &mut listed.worktrees {
            row.branch = Some("refs/heads/topic".into());
        }
        let recorded = LastBranch::Recorded(named("topic"));
        assert_eq!(listed_branch(&listed, root), Some(recorded));
        for row in &mut listed.worktrees {
            row.detached = true;
        }
        assert_eq!(listed_branch(&listed, root), Some(LastBranch::Detached));
    }

    /// A project's whole worktree folder can be deleted, but one that is
    /// elsewhere may be on a disk that isn't connected.
    #[test]
    fn a_missing_folder_outside_the_project_may_be_on_another_disk() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let repository = home.join("project/.git");
        std::fs::create_dir_all(&repository).unwrap();
        let within = home.join("project/.worktrees/topic");
        assert_eq!(may_be_elsewhere(&repository, &within), None);

        let elsewhere = Path::new("/gone/topic");
        let said = may_be_elsewhere(&repository, elsewhere).unwrap();
        assert!(said.starts_with("The folder /gone, which"), "{said}");
        assert!(said.contains("a disk that isn't connected"), "{said}");
        let record = repository.join("worktrees/topic");
        std::fs::create_dir_all(&record).unwrap();
        std::fs::write(record.join("gitdir"), "/gone/topic/.git\n").unwrap();
        let said = may_be_elsewhere(&repository, elsewhere).unwrap();
        assert!(said.starts_with("Git still has a record"), "{said}");
    }

    /// The mount point of a disk that isn't connected stays, as it was before
    /// the worktree was made on the disk. Deleting a worktree changes the
    /// folder that held it.
    #[test]
    fn a_folder_unchanged_since_the_worktree_was_made_may_be_a_mount_point() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let repository = home.join("project/.git");
        let record = repository.join("worktrees/topic");
        std::fs::create_dir_all(&record).unwrap();
        let held = home.join("disk");
        std::fs::create_dir(&held).unwrap();
        let root = held.join("topic");
        assert_eq!(may_be_elsewhere(&repository, &root), None);

        let marker = root.join(".git");
        std::fs::write(record.join("gitdir"), format!("{}\n", marker.display())).unwrap();
        let made = std::fs::File::create(record.join("commondir")).unwrap();
        let changed = held.metadata().unwrap().modified().unwrap();
        let minute = std::time::Duration::from_secs(60);
        made.set_modified(changed + minute).unwrap();
        let said = may_be_elsewhere(&repository, &root).unwrap();
        assert!(said.contains("hasn't changed since"), "{said}");
        assert!(said.contains("git worktree remove"), "{said}");
        made.set_modified(changed - minute).unwrap();
        assert_eq!(may_be_elsewhere(&repository, &root), None);
    }

    /// Git's log of the branch says whether it has moved since the chat ran.
    #[test]
    fn a_branch_with_newer_commits_than_the_chat_has_moved() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let (repository, root) = (home.join("repo.git"), Path::new("/gone/topic"));
        let launch = launch(&home);
        says(&home, "feat/topic");
        let moved = || last_branch(&repository, root, &launch, LastBranch::Unknown).1;
        assert!(!moved(), "nothing says that it did");

        let logs = repository.join("logs/refs/heads/feat");
        std::fs::create_dir_all(&logs).unwrap();
        for (at, expected) in [(1, false), (u64::from(u32::MAX), true)] {
            let entry = format!(
                "{0} {0} A Name <a@example.invalid> {at} +0000\tcommit: x\n",
                "0".repeat(40)
            );
            std::fs::write(logs.join("topic"), entry).unwrap();
            assert_eq!(moved(), expected);
        }
    }

    /// A guess is shown as one, and a chat that was on no branch isn't said
    /// to have left no trace of it.
    #[test]
    fn a_guessed_branch_is_said_to_be_one() {
        let said = |branch: LastBranch, moved, provider, typed: &str| {
            let mut chat = ReturningChat::for_test(None);
            (chat.branch, chat.moved) = (branch, moved);
            chat.session.launch.provider = provider;
            chat.caveats(typed).join(" ")
        };
        let transcript = || LastBranch::Transcript(named("topic"));
        let (claude, codex) = (Provider::Claude, Provider::Codex);

        let started = said(transcript(), Some(false), codex, "topic");
        assert_eq!(
            started,
            "This chat started on topic and may have moved to another branch since."
        );
        let last = said(transcript(), Some(false), claude, "topic");
        assert!(last.contains("may have moved to another branch"), "{last}");
        assert_eq!(said(transcript(), Some(true), codex, "other"), "");

        let device = said(LastBranch::Listed(named("topic")), None, claude, "topic");
        assert!(device.contains("can't be checked"), "{device}");
        let changed = said(
            LastBranch::Listed(named("topic")),
            Some(true),
            claude,
            "topic",
        );
        assert!(changed.starts_with("topic has changed"), "{changed}");
        assert_eq!(
            said(
                LastBranch::Listed(named("topic")),
                Some(false),
                claude,
                "topic"
            ),
            ""
        );

        let unknown = said(LastBranch::Unknown, Some(false), claude, "");
        assert!(unknown.contains("Nothing recorded"), "{unknown}");
        for detached in [LastBranch::Detached, LastBranch::TranscriptDetached] {
            let detached = said(detached, Some(false), claude, "");
            assert!(detached.contains("was on no branch"), "{detached}");
            assert!(!detached.contains("Nothing recorded"), "{detached}");
        }
        let recorded = said(
            LastBranch::Recorded(named("topic")),
            Some(false),
            claude,
            "topic",
        );
        assert!(
            recorded.contains("a disk that isn't connected"),
            "{recorded}"
        );
    }
}
