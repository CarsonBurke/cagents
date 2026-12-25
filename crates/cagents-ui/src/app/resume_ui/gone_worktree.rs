//! Going on with a chat whose worktree was removed.
//!
//! Deleting a worktree keeps its branch, and a provider finds a conversation
//! by the folder it ran in. So the worktree is made again in that folder, on
//! that branch, in the dialog that makes every worktree, and the chat goes on
//! once it is there.

use super::*;

/// A chat to go on with once the worktree it ran in is made again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturningChat {
    card: CardId,
    title: String,
    session: chat::Session,
    /// Whether `card` is open, reading the chat's saved history.
    reader: bool,
    /// The branch the chat was on, where anything still says.
    pub(in crate::app) branch: Option<String>,
    /// Whether that branch was given other commits after the chat last ran.
    pub(in crate::app) moved: bool,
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

    /// Offers to make the worktree `session` ran in again and go on with it
    /// there. `None` when its folder wasn't a project's worktree, or is there.
    pub(in crate::app) fn offer_gone_worktree(
        &self,
        card: CardId,
        title: String,
        session: &chat::Session,
        reader: bool,
    ) -> Option<Task<Message>> {
        let directory = &session.launch.recipe.working_directory;
        let (project, root) = self.worktree_once_at(directory)?;
        let gone = if crate::device::is_remote() {
            project.worktrees.iter().all(|row| row.path != root)
        } else {
            worktree_ui::worktree_is_missing(root)
        };
        if !gone {
            return None;
        }
        let known = self.channel_ui.known_branches.get(root).cloned();
        // Read before the picker closes: a device's transcripts aren't here.
        let listed = self
            .resume_ui
            .rows
            .iter()
            .find(|row| row.card == card)
            .and_then(|row| row.summary.as_ref()?.branch.clone());
        let mut found = GoneWorktree {
            project: project.id,
            repository: project.repository.clone(),
            root: root.to_path_buf(),
            chat: ReturningChat {
                card,
                title,
                session: session.clone(),
                reader,
                branch: known.or(listed).filter(|branch| branch != "HEAD"),
                moved: false,
            },
        };
        if crate::device::is_remote() {
            return Some(cosmic::task::message(Message::ResumeConversation(
                Action::WorktreeGone(Box::new(found)),
            )));
        }
        let (repository, root) = (found.repository.clone(), found.root.clone());
        let (launch, known) = (session.launch.clone(), found.chat.branch.clone());
        Some(cosmic::task::future(async move {
            let read = tokio::task::spawn_blocking(move || {
                last_branch(&repository, &root, &launch, known)
            })
            .await;
            if let Ok((branch, moved)) = read {
                (found.chat.branch, found.chat.moved) = (branch, moved);
            }
            Message::ResumeConversation(Action::WorktreeGone(Box::new(found)))
        }))
    }

    /// Opens the dialog that makes `gone` again.
    pub(super) fn open_gone_worktree(&mut self, gone: GoneWorktree) -> Task<Message> {
        // Another dialog, or another device's projects, came up meanwhile.
        if self.dialogs.worktree.is_some() || self.sidebar_model.project(gone.project).is_none() {
            return Task::none();
        }
        if self.resume_ui.open {
            self.close_resume();
        }
        self.open_worktree_dialog(
            gone.project,
            gone.repository,
            WorktreeDraft {
                branch: gone.chat.branch.clone().unwrap_or_default(),
                destination: gone.root.display().to_string(),
                recreates: Some(folder_name(&gone.root)),
                resumes: Some(gone.chat),
                ..WorktreeDraft::default()
            },
            None,
        )
    }

    /// Opens the worktree just created at `path`: with the chat it was made
    /// again for, or else with the pane a new one starts with.
    pub(in crate::app) fn enter_created_worktree(&mut self, path: PathBuf) -> Task<Message> {
        let Some(chat) = self.resume_ui.coming_back.remove(&path) else {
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

/// The branch a removed worktree was on, and whether it has moved since the
/// chat of `launch` last wrote its transcript. `known` is what a listing said;
/// Git still says for a folder deleted without it, and otherwise the
/// transcript does.
fn last_branch(
    repository: &Path,
    root: &Path,
    launch: &chat::Launch,
    known: Option<String>,
) -> (Option<String>, bool) {
    let transcript = crate::agent::native_history_path(launch);
    let branch = known
        .or_else(|| crate::workspace_model::checkout_branch(repository, root))
        .or_else(|| {
            let read = scan::scan(
                launch.provider,
                transcript.as_deref()?,
                None,
                &AtomicBool::new(false),
            )?;
            read.summary()?.branch.clone()
        })
        // What a transcript calls a checkout on no branch.
        .filter(|branch| branch != "HEAD");
    let moved = branch
        .as_deref()
        .zip(transcript.as_deref())
        .and_then(|(branch, transcript)| {
            let last_ran = std::fs::metadata(transcript).ok()?.modified().ok()?;
            let last_ran = last_ran.duration_since(std::time::UNIX_EPOCH).ok()?;
            Some(last_moved(repository, branch)? > last_ran.as_secs())
        });
    (branch, moved.unwrap_or(false))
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
            branch: branch.map(str::to_owned),
            moved: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With no listing and no Git record left, the transcript says which
    /// branch the chat was on, and Git's log whether it has moved since.
    #[test]
    fn the_transcript_names_the_branch_and_git_whether_it_moved() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let (repository, root) = (home.join("repo.git"), PathBuf::from("/gone/topic"));
        let id = "f0e49307-af96-4edd-b23f-60b185fe4fea";
        let mut launch = ReturningChat::for_test(None).session.launch;
        launch.recipe.working_directory = root.clone();
        launch.session_id = Some(id.into());
        launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            home.join("claude").display().to_string(),
        );
        let last = |known: Option<&str>| {
            last_branch(&repository, &root, &launch, known.map(str::to_owned))
        };
        assert_eq!(last(None), (None, false), "nothing recorded it");

        let folder = home.join("claude/projects/-gone-topic");
        std::fs::create_dir_all(&folder).unwrap();
        let says = |branch: &str| {
            let record = serde_json::json!({
                "type": "user",
                "sessionId": id,
                "cwd": root,
                "gitBranch": branch,
                "message": {"content": "Fix the login"},
            });
            std::fs::write(folder.join(format!("{id}.jsonl")), format!("{record}\n")).unwrap();
        };
        says("HEAD");
        assert_eq!(last(None), (None, false), "it was on no branch");
        says("feat/topic");
        assert_eq!(last(None), (Some("feat/topic".into()), false));

        let logs = repository.join("logs/refs/heads/feat");
        std::fs::create_dir_all(&logs).unwrap();
        for (at, moved) in [(1, false), (u64::from(u32::MAX), true)] {
            let entry = format!(
                "{0} {0} A Name <a@example.invalid> {at} +0000\tcommit: x\n",
                "0".repeat(40)
            );
            std::fs::write(logs.join("topic"), entry).unwrap();
            assert_eq!(last(None), (Some("feat/topic".into()), moved));
        }
        assert_eq!(
            last(Some("feat/other")),
            (Some("feat/other".into()), false),
            "a listing knows better"
        );
    }
}
