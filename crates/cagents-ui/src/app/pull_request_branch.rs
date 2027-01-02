//! What the create pull request dialog knows of its checkout's branch: what
//! would be sent to GitHub first, and what can be filled in from it.

use super::*;
use cagents_source_control::{BranchPush, NotPublished, PullRequestBranch, Sends};

/// How long a checkout may take to say what its branch would send.
const BRANCH_READ: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BranchState {
    /// Only this read's answer counts.
    pub(super) read_id: u64,
    /// GitHub said it lacks the branch.
    pub(super) gone: bool,
    pub(super) filled: Filled,
    pub(super) read: BranchRead,
}

/// A branch with nothing to send first, to be read again before the pull
/// request is made from what GitHub has.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct BranchCheck {
    worktree: PathBuf,
    name: String,
    repository: GitHubRepoKey,
    gone: bool,
    /// What the dialog showed.
    sends: Sends,
    line: Option<String>,
}

/// What was last put in each field for the person, and `None` for one they
/// wrote. A field that no longer holds it is theirs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Filled {
    pub(super) head: Option<String>,
    pub(super) base: Option<String>,
    pub(super) title: Option<String>,
    pub(super) body: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BranchRead {
    Reading,
    Read(Box<PullRequestBranch>),
    Failed,
}

impl BranchState {
    /// Before the first read of `dialog`'s branch, and before what the person
    /// wrote is put back; `None` for a dialog that has no checkout on one.
    pub(super) fn of(dialog: &PullRequestDialog) -> Option<Box<Self>> {
        if dialog.worktree.is_none() || dialog.branch.is_empty() {
            return None;
        }
        Some(Box::new(Self {
            read_id: 0,
            gone: false,
            filled: Filled {
                head: Some(dialog.branch.clone()),
                base: Some(dialog.base.clone()),
                title: Some(String::new()),
                body: Some(String::new()),
            },
            read: BranchRead::Reading,
        }))
    }
}

/// Puts `new` in `field` where that still holds what was last put there.
fn fill_field(field: &mut String, filled: &mut Option<String>, new: String) {
    if filled.as_ref() != Some(&*field) {
        *filled = None;
    } else if !new.is_empty() {
        field.clone_from(&new);
        *filled = Some(new);
    }
}

/// Whether `body` is still what was put in it. An editor may give its text
/// back otherwise than it was put in.
pub(super) fn untouched(body: &PullRequestDescription, filled: Option<&str>) -> bool {
    filled.is_some_and(|filled| *body == PullRequestDescription::from(filled))
}

impl PullRequestDialog {
    /// What Create sends first. A head the person typed is used as written.
    pub(super) fn push(&self) -> Option<&BranchPush> {
        match &self.read_of_head()?.sends {
            Sends::Publish(push) | Sends::More(push) => Some(push),
            Sends::Nothing | Sends::Blocked => None,
        }
    }

    /// What Create reads again first, as it sends nothing: a commit made since
    /// would be left out without a word.
    pub(super) fn check(&self) -> Option<BranchCheck> {
        let read = self.read_of_head()?;
        if self.push().is_some() {
            return None;
        }
        Some(BranchCheck {
            worktree: self.worktree.clone()?,
            name: self.branch.clone(),
            repository: self.repository.clone(),
            gone: self.reading.as_ref()?.gone,
            sends: read.sends.clone(),
            line: read.line.clone(),
        })
    }

    /// What was read of the branch, while the head is that branch.
    fn read_of_head(&self) -> Option<&PullRequestBranch> {
        match &self.reading.as_ref()?.read {
            BranchRead::Read(read) if self.head.trim() == read.head => Some(read),
            _ => None,
        }
    }

    /// What to suggest for the head, of the branches `names`. The checkout's
    /// own is named as it is pushed, such as `owner:branch` from a fork: by
    /// its plain name it would be the base repository's, and none of its
    /// commits would be sent first.
    pub(super) fn heads(&self, names: Vec<String>) -> Vec<String> {
        let pushed = match self.reading.as_ref().map(|state| &state.read) {
            Some(BranchRead::Read(read)) if read.head != self.branch => &read.head,
            _ => return names,
        };
        let typed = self.head.trim();
        // A name typed in full isn't among `names`.
        let typed_own = (typed == self.branch).then(|| self.branch.clone());
        let mut heads = Vec::with_capacity(names.len() + 1);
        for name in typed_own.into_iter().chain(names) {
            let head = if name == self.branch {
                pushed.clone()
            } else {
                name
            };
            if head != typed && !heads.contains(&head) {
                heads.push(head);
            }
        }
        heads
    }

    /// Whether Create waits for the read, or has nothing to propose.
    pub(super) fn held(&self) -> bool {
        if self.is_reading() {
            let head = self.head.trim();
            return head == self.branch
                || head
                    .rsplit_once(':')
                    .is_some_and(|(_, branch)| branch == self.branch);
        }
        self.read_of_head().is_some_and(|read| {
            read.sends == Sends::Blocked && (read.base.is_empty() || self.base.trim() == read.base)
        })
    }

    fn is_reading(&self) -> bool {
        self.reading
            .as_ref()
            .is_some_and(|state| state.read == BranchRead::Reading)
    }

    pub(super) fn create_label(&self) -> &'static str {
        match self.read_of_head().map(|read| &read.sends) {
            Some(Sends::Publish(_)) => "Publish and create",
            Some(Sends::More(_)) => "Push and create",
            Some(Sends::Nothing | Sends::Blocked) | None => "Create",
        }
    }

    /// What Create sends first, or why it sends nothing.
    pub(super) fn branch_line(&self) -> Option<String> {
        let state = self.reading.as_ref()?;
        match &state.read {
            BranchRead::Reading => self.held().then(|| format!("Reading {}…", self.branch)),
            BranchRead::Read(_) => {
                let read = self.read_of_head()?;
                if read.sends == Sends::Blocked && !self.held() {
                    return None;
                }
                if read.uncounted.is_some() && self.base.trim() != read.base {
                    return read.uncounted.clone();
                }
                read.line.clone()
            }
            BranchRead::Failed => {
                let head = self.head.trim();
                let matches = head == self.branch
                    || head
                        .rsplit_once(':')
                        .is_some_and(|(_, branch)| branch == self.branch);
                matches.then(|| {
                    format!(
                        "This doesn't publish {}: cagents couldn't read the checkout.",
                        self.branch
                    )
                })
            }
        }
    }

    /// Takes what was read, and puts it in the fields the person hasn't
    /// written in. Returns whether the description changed, which it doesn't
    /// while they are `dictating` it.
    fn fill(&mut self, mut read: Box<PullRequestBranch>, dictating: bool) -> bool {
        let Some(state) = &mut self.reading else {
            return false;
        };
        let filled = &mut state.filled;
        fill_field(&mut self.head, &mut filled.head, read.head.clone());
        fill_field(&mut self.base, &mut filled.base, read.base.clone());
        fill_field(
            &mut self.title,
            &mut filled.title,
            std::mem::take(&mut read.title),
        );
        let body = std::mem::take(&mut read.body);
        let mut described = false;
        if !dictating {
            if !untouched(&self.body, filled.body.as_deref()) {
                filled.body = None;
            } else if !body.is_empty() && filled.body.as_ref() != Some(&body) {
                self.body = body.as_str().into();
                filled.body = Some(body);
                described = true;
            }
        }
        state.read = BranchRead::Read(read);
        described
    }

    /// Notes that GitHub lacks the branch, though it seemed to have it.
    /// Returns false where that is nothing the next read could help with:
    /// the branch wasn't to be published, or the head is another one.
    pub(super) fn lost_branch(&mut self) -> bool {
        let known = self
            .read_of_head()
            .is_some_and(|read| read.sends == Sends::Nothing && read.line.is_none());
        if known && let Some(state) = &mut self.reading {
            state.gone = true;
        }
        known
    }

    /// Notes that GitHub has the branch now, as it was just pushed there.
    pub(super) fn found_branch(&mut self) {
        if let Some(state) = &mut self.reading {
            state.gone = false;
        }
    }
}

impl BranchCheck {
    /// Reads the branch again; `Err` where that shows anything the dialog
    /// didn't.
    pub(super) async fn run(self) -> Result<(), PullRequestNotSent> {
        let now = read_branch(
            self.worktree.clone(),
            self.name.clone(),
            self.repository.clone(),
            self.gone,
        )
        .await;
        self.compare(now)
    }

    fn compare(self, now: Result<PullRequestBranch, String>) -> Result<(), PullRequestNotSent> {
        let branch = self.name;
        match now {
            Ok(now) if now.sends == Sends::Nothing && now.line.is_none() => Ok(()),
            Ok(now) if now.sends == self.sends && now.line == self.line => Ok(()),
            Ok(now) if now.unanswered => Err(PullRequestNotSent::BranchUnread {
                branch,
                cause: now.line.unwrap_or_default(),
            }),
            Ok(_) => Err(PullRequestNotSent::BranchChanged { branch }),
            Err(cause) => Err(PullRequestNotSent::BranchUnread { branch, cause }),
        }
    }
}

/// Reads what `name`, checked out in `worktree`, would send, where that is.
async fn read_branch(
    worktree: PathBuf,
    name: String,
    repository: GitHubRepoKey,
    gone: bool,
) -> Result<PullRequestBranch, String> {
    let cancellation = CancellationToken::new();
    let stopped = cancellation.clone();
    let read = tokio::task::spawn_blocking(move || {
        cagents_source_control::read_pull_request_branch(
            worktree,
            &name,
            &repository,
            gone,
            &stopped,
            ask_checkout,
        )
    });
    match tokio::time::timeout(BRANCH_READ, read).await {
        Ok(Ok(read)) => read,
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => {
            cancellation.cancel();
            Err("it took too long".into())
        }
    }
}

/// Pushes `branch` as the dialog showed it.
pub(super) async fn publish(push: BranchPush, branch: String) -> Result<(), PullRequestNotSent> {
    let pushed = tokio::task::spawn_blocking(move || {
        cagents_source_control::publish_branch(push, &CancellationToken::default(), ask_checkout)
    })
    .await
    .unwrap_or_else(|error| {
        Err(NotPublished::Unknown {
            cause: error.to_string(),
            timed_out: false,
        })
    });
    pushed.map_err(|why| PullRequestNotSent::NotPublished {
        branch,
        why,
        device: crate::device::selected().map(|device| device.name.clone()),
    })
}

impl Cagents {
    /// Reads the open dialog's branch where its worktree is.
    pub(super) fn read_pull_request_branch(&mut self) -> Task<Message> {
        let read_id = self.dialogs.pull_request_reads.wrapping_add(1);
        self.dialogs.pull_request_reads = read_id;
        let Some(dialog) = &mut self.dialogs.pull_request else {
            return Task::none();
        };
        let (Some(worktree), Some(state)) = (dialog.worktree.clone(), &mut dialog.reading) else {
            return Task::none();
        };
        state.read_id = read_id;
        state.read = BranchRead::Reading;
        let gone = state.gone;
        let (name, repository) = (dialog.branch.clone(), dialog.repository.clone());
        cosmic::task::future(async move {
            let result = read_branch(worktree, name, repository, gone).await;
            Message::PullRequestBranchRead {
                read_id,
                result: result.map(Box::new),
            }
        })
    }

    pub(super) fn pull_request_branch_read(
        &mut self,
        read_id: u64,
        result: Result<Box<PullRequestBranch>, String>,
    ) {
        let dictating = self.pull_request_dictating();
        let Some(dialog) = &mut self.dialogs.pull_request else {
            return;
        };
        let Some(state) = dialog
            .reading
            .as_mut()
            .filter(|state| state.read_id == read_id)
        else {
            return;
        };
        match result {
            Ok(read) => {
                if dialog.fill(read, dictating) {
                    self.pull_request_dictation_edited();
                }
            }
            // An older device creates it from what GitHub has, as it did.
            Err(error) if cagents_source_control::predates_request(&error) => {
                dialog.reading = None;
            }
            Err(error) => {
                tracing::warn!(%error, "could not read the branch of a new pull request");
                state.read = BranchRead::Failed;
            }
        }
    }
}

/// Answers where the dialog's worktree is. Nobody can cancel this, so a hook
/// here has the usual time limit.
fn ask_checkout(
    request: RepositoryRequest,
    cancellation: &CancellationToken,
) -> Result<RepositoryReply, String> {
    if crate::device::is_remote() {
        cagents_source_control::answer_repository(request, cancellation)
    } else {
        cagents_source_control::answer_within_limit(request, cancellation)
    }
}

#[cfg(test)]
mod tests;
