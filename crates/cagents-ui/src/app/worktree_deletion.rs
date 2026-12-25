//! What deleting a worktree would lose. Every confirmation asks the daemon
//! when it opens, shows the answer, and sends back that same answer, so the
//! deletion runs only on what the person saw.
use super::*;
use crate::{
    candidates::{Candidate, CandidateId},
    device_service::{WorktreeDeletionError, worktree_removal::CheckoutIdentity},
    model::WorktreeId,
    persistence::StateStore,
    repository::{RemovedWorktree, WorktreeLockStatus},
    worktree_cleanup::{WORKTREE_CHANGED, is_worktree_changed},
    worktree_content::{Blocker, Verdict},
    worktree_deletion::{Confirmed, Content, Judgement, Reply, Request, Review, SessionKind},
};

/// Reviews and deletions this window has running at once. Each review reads a
/// whole worktree, and the daemon refuses more removals than it can reserve,
/// so a large selection takes turns.
static REVIEWS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static DELETIONS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// Runs blocking `work` once one of `turns` is free.
async fn in_turn<T: Send + 'static>(
    turns: &tokio::sync::Semaphore,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    // Neither semaphore is ever closed.
    let _turn = turns.acquire().await;
    tokio::task::spawn_blocking(work).await
}

/// [`review`], in its turn. `creations` holds this window's worktree
/// creations, one of which may have stopped before unlocking its worktree.
/// Beside the answer is what the person should know of the open candidates
/// filed from the worktree.
pub(super) async fn reviewed(
    subject: Subject,
    creations: Option<Arc<StateStore>>,
    cause: Cause,
) -> (Answer, Option<String>) {
    in_turn(&REVIEWS, move || {
        let answer = review_unlocked(&subject, review, |subject| {
            creations.is_some_and(|store| clear_abandoned_lock(subject, &store))
        });
        beside_candidates(
            answer,
            &subject,
            &cause,
            crate::device_service::request_open_candidates,
        )
    })
    .await
    .unwrap_or_else(|error| (Answer::unknown(&error.to_string()), None))
}

/// [`delete`], in its turn, with `after` on what it deleted.
pub(super) async fn deleted(
    subject: Subject,
    consent: Consent,
    cause: Cause,
    after: impl FnOnce(&Subject, &Done) + Send + 'static,
) -> Result<Box<Done>, Failure> {
    in_turn(&DELETIONS, move || {
        // Another candidate may have been filed since the review.
        ensure_unshared(
            &subject,
            &consent,
            &cause,
            crate::device_service::request_open_candidates,
        )?;
        let done = delete(&subject, &consent)?;
        after(&subject, &done);
        Ok(Box::new(done))
    })
    .await
    .unwrap_or_else(|error| Err(Failure::retry(error.to_string())))
}

/// Removes Git's record of a worktree whose folder is gone, in its turn.
pub(super) async fn record_removed(subject: Subject) -> Result<Box<Done>, String> {
    in_turn(&DELETIONS, move || {
        remove_record(
            &subject.path,
            review(&subject),
            |consent| delete(&subject, consent),
            || project_ui::worktree_is_listed(&subject),
        )
    })
    .await
    .unwrap_or_else(|error| Err(error.to_string()))
}

/// Has `delete` remove what `answer` reviewed at `path` only if that is the
/// record of a deleted worktree alone: nobody was shown what else would go, or
/// asked about a disk.
fn remove_record(
    path: &Path,
    answer: Answer,
    delete: impl FnOnce(&Consent) -> Result<Done, Failure>,
    is_listed: impl FnOnce() -> Result<bool, String>,
) -> Result<Box<Done>, String> {
    if let Some(reason) = answer.refusal() {
        // Something else may have removed it since, which is all that was asked.
        return if is_listed() == Ok(false) {
            Ok(Box::default())
        } else {
            Err(reason)
        };
    }
    let Some(review) = answer.review() else {
        return Err("Update cagents on that device, then try again.".into());
    };
    match &review.content {
        Content::Missing { .. } => {}
        Content::Disconnected { .. } => {
            return Err(format!(
                "It may be on a disk that isn't connected. If so, connect the disk: Git needs the \
                 record to use it again.\n\n\
                 If it is gone for good, delete it in the Worktrees pane if it is still listed \
                 there, which saves commits that only its log still has. Otherwise run this in \
                 the project, which drops them:\n\
                 git worktree remove {}\n\n{}",
                crate::process::shell_quote(&path.to_string_lossy()),
                crate::repository::ON_ANOTHER_DEVICE
            ));
        }
        Content::Inspected(_) | Content::WithDiscards { .. } => {
            return Err("Its folder is there again.".into());
        }
    }
    if !review.sessions.is_empty() {
        return Err("Chats or terminals are still open in it. Close them, then try again.".into());
    }
    let consent = Consent::Review {
        review: Arc::new(review.clone()),
        delete_branch: false,
    };
    delete(&consent)
        .map(Box::new)
        .map_err(|failure| failure.reason)
}

/// Names listed in one line before "and N more".
const NAMED: usize = 3;

/// The worktree a daemon is asked about.
#[derive(Debug, Clone)]
pub(super) struct Subject {
    pub(super) repository: PathBuf,
    pub(super) path: PathBuf,
    /// A device window's main checkout, by which a device that predates
    /// [`crate::worktree_deletion`] names its worktrees.
    pub(super) device_main: Option<PathBuf>,
}

/// Why a worktree is to go, which decides what an open candidate filed from
/// it changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Cause {
    /// The person chose the worktree. They are told of the candidate.
    Chosen,
    /// The person dismissed candidates, or is about to dismiss these.
    /// Another one keeps the worktree.
    Dismissal(Vec<CandidateId>),
}

/// The daemon's answer about one worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Reviewed(Arc<Review>),
    /// A device from before reviews would remove it: it is clean. The
    /// identity binds the removal where the device supports that.
    DeviceRemovable(Option<Box<CheckoutIdentity>>),
    /// It stays when its candidate is dismissed: another open one uses it, as
    /// this says, or none could be ruled out.
    Kept(String),
    /// Why there is nothing to confirm, as sentences.
    Refused(String),
}

/// What the person confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Consent {
    Review {
        review: Arc<Review>,
        /// Whether the branch goes with the worktree.
        delete_branch: bool,
    },
    Device(Option<Box<CheckoutIdentity>>),
}

impl Consent {
    /// Whether the branch goes with the worktree.
    pub(super) fn deletes_branch(&self) -> bool {
        matches!(
            self,
            Self::Review {
                delete_branch: true,
                ..
            }
        )
    }

    /// The folder to delete, named as candidates name it where the daemon
    /// resolved it. One that isn't there may be on a disk that comes back.
    fn folder<'a>(&'a self, subject: &'a Subject) -> &'a Path {
        match self {
            Self::Review { review, .. } => review
                .inspection()
                .map_or(subject.path.as_path(), |inspection| {
                    inspection.path.as_path()
                }),
            Self::Device(_) => &subject.path,
        }
    }
}

impl Answer {
    pub(super) fn unknown(error: &str) -> Self {
        Self::Refused(format!(
            "Couldn't check what would be lost: {}.",
            error.trim_end_matches('.')
        ))
    }

    /// What confirming agrees to. The branch goes too only when
    /// `delete_branch` asks for it and the review shows that it can.
    pub(super) fn consent(&self, delete_branch: bool) -> Option<Consent> {
        match self {
            Self::Reviewed(review) => review.refusal().is_none().then(|| Consent::Review {
                review: Arc::clone(review),
                delete_branch: delete_branch && landed_branch(review).is_some(),
            }),
            Self::DeviceRemovable(identity) => Some(Consent::Device(identity.clone())),
            Self::Kept(_) | Self::Refused(_) => None,
        }
    }

    pub(super) fn review(&self) -> Option<&Review> {
        match self {
            Self::Reviewed(review) => Some(review),
            _ => None,
        }
    }

    /// Why there is nothing to confirm.
    pub(super) fn refusal(&self) -> Option<String> {
        match self {
            Self::Reviewed(review) => review.refusal(),
            Self::DeviceRemovable(_) => None,
            Self::Kept(reason) | Self::Refused(reason) => Some(reason.clone()),
        }
    }
}

#[cfg(test)]
impl Answer {
    /// Nothing would be lost, and no session is there.
    pub(super) fn clean() -> Self {
        use crate::worktree_content::Inspection;
        Self::Reviewed(Arc::new(Review {
            content: Content::Inspected(Inspection {
                path: "/repo/feature".into(),
                branch: Some("feature".into()),
                head: Some("0123456789abcdef0123456789abcdef01234567".into()),
                verdict: Verdict::CommitsKept,
                landed_in: None,
                staged: 0,
                modified: 0,
                untracked: 0,
                untracked_bytes: 0,
                filtered: Vec::new(),
                nested: Vec::new(),
                ignored: Vec::new(),
                ignored_total: 0,
                token: Some("token".into()),
            }),
            merged_pull_request: None,
            unpushed: None,
            sessions: Vec::new(),
            judgement: Some(Judgement {
                disposable: Some(crate::repository::default_disposable_ignored_directories()),
                ..Default::default()
            }),
        }))
    }
}

#[derive(Debug)]
struct Check {
    number: u64,
    answer: Option<Answer>,
    /// What the person should know of the open candidates filed from it.
    candidates: Option<String>,
}

/// The answers the open confirmations wait for or show, by worktree.
#[derive(Debug, Default)]
pub(super) struct Checks {
    /// Numbers each question, so an answer to an earlier one is dropped.
    next: u64,
    checks: HashMap<WorktreeId, Check>,
}

impl Checks {
    pub(super) fn ask(&mut self, worktree: WorktreeId) -> u64 {
        self.next += 1;
        let check = Check {
            number: self.next,
            answer: None,
            candidates: None,
        };
        self.checks.insert(worktree, check);
        self.next
    }

    /// Whether `answer` was to the latest question about `worktree`.
    pub(super) fn answered(
        &mut self,
        worktree: WorktreeId,
        number: u64,
        answer: Answer,
        candidates: Option<String>,
    ) -> bool {
        match self.checks.get_mut(&worktree) {
            Some(check) if check.number == number => {
                check.answer = Some(answer);
                check.candidates = candidates;
                true
            }
            _ => false,
        }
    }

    pub(super) fn answer(&self, worktree: WorktreeId) -> Option<&Answer> {
        self.checks.get(&worktree)?.answer.as_ref()
    }

    pub(super) fn candidates(&self, worktree: WorktreeId) -> Option<&str> {
        self.checks.get(&worktree)?.candidates.as_deref()
    }

    /// The number of the question about `worktree` that waits for its answer.
    pub(super) fn pending(&self, worktree: WorktreeId) -> Option<u64> {
        let check = self.checks.get(&worktree)?;
        check.answer.is_none().then_some(check.number)
    }
}

/// Why a confirmed deletion stopped, and whether its row may simply run it
/// again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub(super) reason: String,
    /// What the user confirmed may no longer be what is there, so its row
    /// asks again rather than retrying on the old confirmation.
    pub(super) reconfirm: bool,
}

impl Failure {
    pub(super) fn retry(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            reconfirm: false,
        }
    }

    pub(super) fn reconfirm(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            reconfirm: true,
        }
    }
}

/// A finished deletion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Done {
    /// By which its creation is released; `None` for a device's worktree or
    /// one whose folder was already gone.
    pub(super) worktree: Option<RemovedWorktree>,
    /// The unsaved work the person was told would be saved, or commits the
    /// worktree had moved away from.
    pub(super) saved: Option<Saved>,
    pub(super) branch: BranchOutcome,
}

/// What became of the branch of a deleted worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum BranchOutcome {
    #[default]
    Kept,
    /// It had none, or its device is too old to say whether it had.
    Unstated,
    Deleted,
    /// Why it was kept although its deletion was confirmed.
    DeletionFailed(String),
    /// Its deletion was confirmed, but the answer was lost.
    Unknown,
}

/// What a finished deletion saved of a worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// Uncommitted changes.
    Changes,
    /// Commits no branch holds, with any uncommitted changes.
    Work,
    /// Unsaved work that no snapshot can hold. A snapshot was made all the
    /// same: of commits it had moved away from, or by an older daemon.
    Remainder,
    /// At most commits it had moved away from; nothing in it was unsaved.
    MovedAwayFrom,
}

/// Where a finished deletion saved what a worktree held, and what it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Saved {
    held: Held,
    /// The ignored files that went with the folder, by name, which no snapshot
    /// keeps; `None` when there were none.
    pub(super) ignored: Option<String>,
    /// `None` when the answer that named it was lost.
    pub(super) refname: Option<String>,
}

impl Saved {
    pub(super) fn from_review(review: &Review, refname: Option<String>) -> Option<Self> {
        let inspection = review.inspection();
        let keeps_work = inspection.is_some_and(|inspection| inspection.snapshot_keeps_work());
        let held = match inspection.map(|inspection| &inspection.verdict) {
            Some(Verdict::Unsaved {
                unreachable: true, ..
            }) if keeps_work => Held::Work,
            Some(_) if keeps_work => Held::Changes,
            // No review promised these, so only a snapshot tells of them.
            _ if refname.is_none() => return None,
            Some(Verdict::Unsaved { .. }) => Held::Remainder,
            _ => Held::MovedAwayFrom,
        };
        Some(Self {
            held,
            ignored: inspection.and_then(|found| left_out(found, disposable(review))),
            refname,
        })
    }

    /// What a finished worktree, which the daemon deleted by itself, was
    /// recorded in.
    pub(super) fn finished(refname: String) -> Self {
        Self {
            held: Held::MovedAwayFrom,
            ignored: None,
            refname: Some(refname),
        }
    }

    /// Whether it surely has unsaved work.
    pub(super) fn unsaved(&self) -> bool {
        matches!(self.held, Held::Changes | Held::Work)
    }
}

/// `review`s the worktree, and again if a lock stopped that and `clear_lock`
/// removed it.
fn review_unlocked(
    subject: &Subject,
    review: impl Fn(&Subject) -> Answer,
    clear_lock: impl FnOnce(&Subject) -> bool,
) -> Answer {
    let answer = review(subject);
    let locked = answer
        .review()
        .and_then(Review::inspection)
        .is_some_and(|inspection| matches!(inspection.verdict, Verdict::Blocked(Blocker::Locked)));
    if locked && clear_lock(subject) {
        review(subject)
    } else {
        answer
    }
}

/// What the open candidates filed from the worktree make of an `answer` that
/// lets it go: they keep it from a dismissal of others, and are something to
/// know of for a person who chose to delete it.
fn beside_candidates(
    answer: Answer,
    subject: &Subject,
    cause: &Cause,
    open: impl FnOnce() -> Result<Vec<Candidate>, String>,
) -> (Answer, Option<String>) {
    let Some(consent) = answer.consent(false) else {
        return (answer, None);
    };
    match cause {
        Cause::Chosen => {
            let titles = filed_from(subject, &consent, &[], open)
                .inspect_err(|error| tracing::warn!(%error, "could not read the open candidates"))
                .unwrap_or_default();
            (answer, crate::candidates::losing_checkout(&titles))
        }
        Cause::Dismissal(closing) => match filed_from(subject, &consent, closing, open) {
            Ok(titles) => (
                crate::candidates::keeping(&titles).map_or(answer, Answer::Kept),
                None,
            ),
            Err(error) => (Answer::Kept(unknown_candidates(&error)), None),
        },
    }
}

/// Stops the deletion a dismissal leads to while an open candidate was filed
/// from the worktree. Those dismissed are closed by now, so one that is open
/// is another, or one whose dismissal failed.
fn ensure_unshared(
    subject: &Subject,
    consent: &Consent,
    cause: &Cause,
    open: impl FnOnce() -> Result<Vec<Candidate>, String>,
) -> Result<(), Failure> {
    if *cause == Cause::Chosen {
        return Ok(());
    }
    let titles = filed_from(subject, consent, &[], open)
        .map_err(|error| Failure::retry(unknown_candidates(&error)))?;
    crate::candidates::keeping(&titles).map_or(Ok(()), |reason| Err(Failure::retry(reason)))
}

fn unknown_candidates(error: &str) -> String {
    format!(
        "Couldn't check whether another open candidate uses it: {}.",
        error.trim_end_matches('.')
    )
}

/// The titles of the open candidates filed from the folder `consent` deletes,
/// without those in `closing`.
fn filed_from(
    subject: &Subject,
    consent: &Consent,
    closing: &[CandidateId],
    open: impl FnOnce() -> Result<Vec<Candidate>, String>,
) -> Result<Vec<String>, String> {
    let folder = consent.folder(subject);
    Ok(open()?
        .into_iter()
        .filter(|candidate| {
            candidate.worktree.starts_with(folder) && !closing.contains(&candidate.id)
        })
        .map(|candidate| candidate.title)
        .collect())
}

/// Unlocks the worktree if a creation in `store` locked it and stopped
/// before unlocking it. Any other lock stays. Blocks.
fn clear_abandoned_lock(subject: &Subject, store: &StateStore) -> bool {
    // A device's worktree is not in a repository Git can open here.
    if subject.device_main.is_some() {
        return false;
    }
    let git = RepositoryService::system("git");
    let cancellation = CancellationToken::new();
    let (repository, path) = (&subject.repository, &subject.path);
    let cleared = match git.classify_worktree_lock(store, repository, path, &cancellation) {
        Ok(WorktreeLockStatus::Stale(creation)) => {
            git.unlock_stale_worktree(store, repository, path, creation, &cancellation)
        }
        Ok(_) => return false,
        Err(error) => Err(error),
    };
    cleared
        .inspect_err(|error| {
            tracing::warn!(
                worktree = %path.display(),
                %error,
                "could not clear the lock an interrupted creation left"
            );
        })
        .is_ok()
}

/// Asks the daemon what deleting the worktree would lose. Blocks.
pub(super) fn review(subject: &Subject) -> Answer {
    review_with(
        subject,
        crate::device_service::request_worktree_review,
        crate::device_service::request_worktree_removal_check,
    )
}

fn review_with(
    subject: &Subject,
    ask: impl FnOnce(PathBuf, PathBuf) -> Result<Option<Box<Review>>, WorktreeDeletionError>,
    ask_older: impl FnOnce(
        PathBuf,
        String,
    ) -> Result<crate::device_service::worktree_removal::CheckResult, String>,
) -> Answer {
    use crate::device_service::worktree_removal::CheckResult;
    match ask(subject.repository.clone(), subject.path.clone()) {
        Ok(Some(review)) => Answer::Reviewed(Arc::from(review)),
        Ok(None) => {
            let Some(main) = &subject.device_main else {
                return Answer::Refused(OUTDATED_SERVICE.into());
            };
            let Some(name) = project_ui::device_worktree_name(main, &subject.path) else {
                return Answer::Refused(project_ui::DEVICE_WORKTREE_OUTSIDE.into());
            };
            match ask_older(main.clone(), name) {
                Ok(CheckResult::Removable(identity)) => {
                    Answer::DeviceRemovable(identity.map(Box::new))
                }
                Ok(CheckResult::Refused(refusal)) => Answer::Refused(format!(
                    "{} won't delete this worktree. {}",
                    project_ui::device_label(),
                    project_ui::sentence(&refusal)
                )),
                Err(error) => Answer::unknown(&error),
            }
        }
        Err(WorktreeDeletionError::Refused(reason)) => Answer::Refused(reason),
        Err(
            WorktreeDeletionError::Unreachable(error) | WorktreeDeletionError::Unanswered(error),
        ) => Answer::unknown(&error),
    }
}

const OUTDATED_SERVICE: &str = "cagents' background service is older than this window and can't \
     check what would be lost. Restart it, then try again.";

/// What a review by a service from before [`Judgement`] leaves out.
const UNJUDGED: &str = "cagents' background service is older than this window, so it didn't look \
     for stashed changes or for pull requests into the branch.";
/// The same where the branch stays anyway.
pub(super) const STASH_UNJUDGED: &str = "cagents' background service is older than this window, \
     so it didn't look for stashed changes.";

/// Deletes the worktree on the person's `consent`. Blocks.
pub(super) fn delete(subject: &Subject, consent: &Consent) -> Result<Done, Failure> {
    match consent {
        Consent::Review {
            review,
            delete_branch,
        } => delete_looking_again(
            subject,
            review,
            *delete_branch,
            || self::review(subject),
            crate::device_service::request_worktree_deletion,
            || project_ui::worktree_is_listed(subject),
        ),
        Consent::Device(identity) => delete_on_older_device(
            subject,
            identity.as_deref(),
            |main, name, identity| {
                crate::device_service::request_worktree_removal(main, name, identity, true)
            },
            project_ui::worktree_is_listed,
        ),
    }
}

/// Deletes the checkout that `identity` names and no other at its path, where
/// the device can tell them apart.
fn delete_on_older_device(
    subject: &Subject,
    identity: Option<&CheckoutIdentity>,
    remove: impl FnOnce(PathBuf, String, Option<CheckoutIdentity>) -> Result<(), String>,
    is_listed: impl FnOnce(&Subject) -> Result<bool, String>,
) -> Result<Done, Failure> {
    let main = subject
        .device_main
        .as_deref()
        .ok_or_else(|| Failure::reconfirm(WORKTREE_CHANGED))?;
    project_ui::delete_device_worktree(subject, main, identity.cloned(), remove, is_listed)
        .map(|()| Done {
            branch: BranchOutcome::Unstated,
            ..Done::default()
        })
        .map_err(|reason| {
            // A device daemon may word it as an older release did.
            if is_worktree_changed(&reason) {
                Failure::reconfirm(WORKTREE_CHANGED)
            } else {
                Failure::retry(reason)
            }
        })
}

/// [`delete_reviewed`], once a second `look` found nothing new that speaks for
/// a branch that goes too. The token binds what the worktree holds, not a stash
/// or a pull request that came up while the dialog was open or the deletion
/// waited.
fn delete_looking_again(
    subject: &Subject,
    review: &Review,
    delete_branch: bool,
    look: impl FnOnce() -> Answer,
    ask: impl FnOnce(Request) -> Result<Option<Reply>, WorktreeDeletionError>,
    is_listed: impl FnOnce() -> Result<bool, String>,
) -> Result<Done, Failure> {
    if delete_branch {
        nothing_new(review, &look())?;
    }
    delete_reviewed(subject, review, delete_branch, ask, is_listed)
}

/// Stops the deletion unless `now` has no [`branch_doubts`] beyond those of the
/// `confirmed` review.
fn nothing_new(confirmed: &Review, now: &Answer) -> Result<(), Failure> {
    let now = match now {
        Answer::Reviewed(now) => now,
        Answer::DeviceRemovable(_) => return Err(Failure::reconfirm(OUTDATED_SERVICE)),
        Answer::Refused(reason) => return Err(Failure::retry(reason.as_str())),
    };
    // A folder that is gone has no judgement to compare.
    if now.inspection().is_none() {
        return Err(Failure::reconfirm(WORKTREE_CHANGED));
    }
    let known = branch_doubts(confirmed);
    let mut new = branch_doubts(now);
    new.retain(|doubt| !known.contains(doubt));
    if new.is_empty() {
        Ok(())
    } else {
        Err(Failure::reconfirm(new.join(" ")))
    }
}

fn delete_reviewed(
    subject: &Subject,
    review: &Review,
    delete_branch: bool,
    ask: impl FnOnce(Request) -> Result<Option<Reply>, WorktreeDeletionError>,
    is_listed: impl FnOnce() -> Result<bool, String>,
) -> Result<Done, Failure> {
    let token = review
        .token()
        .ok_or_else(|| Failure::reconfirm(WORKTREE_CHANGED))?;
    let request = Request::Delete(Box::new(Confirmed {
        repository: subject.repository.clone(),
        path: subject.path.clone(),
        token: token.to_owned(),
        sessions: review.sessions.clone(),
        discard: review.loses_content(),
        delete_branch,
    }));
    let branch = match &review.content {
        Content::Inspected(inspection) | Content::WithDiscards { inspection, .. } => {
            &inspection.branch
        }
        Content::Missing { branch, .. } | Content::Disconnected { branch, .. } => branch,
    };
    let not_deleted = if branch.is_some() {
        BranchOutcome::Kept
    } else {
        BranchOutcome::Unstated
    };
    match ask(request) {
        Ok(Some(Reply::Deleted(deleted))) => Ok(Done {
            worktree: deleted.worktree,
            saved: Saved::from_review(review, deleted.snapshot.map(|snapshot| snapshot.refname)),
            branch: match (deleted.deleted_branch, deleted.branch_error) {
                (Some(_), _) => BranchOutcome::Deleted,
                (None, Some(error)) => BranchOutcome::DeletionFailed(error),
                (None, None) => not_deleted,
            },
        }),
        Ok(Some(Reply::Changed { reason })) => Err(Failure::reconfirm(reason)),
        Ok(Some(Reply::Reviewed(_))) => Err(Failure::retry("cagents gave an unexpected answer.")),
        Ok(None) => Err(Failure::reconfirm(OUTDATED_SERVICE)),
        // A lost answer may follow a finished deletion.
        Err(WorktreeDeletionError::Unanswered(_)) if is_listed() == Ok(false) => Ok(Done {
            saved: Saved::from_review(review, None),
            branch: if delete_branch {
                BranchOutcome::Unknown
            } else {
                not_deleted
            },
            ..Done::default()
        }),
        Err(
            WorktreeDeletionError::Refused(error)
            | WorktreeDeletionError::Unreachable(error)
            | WorktreeDeletionError::Unanswered(error),
        ) => Err(Failure::retry(error)),
    }
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// "a", "a and b" or "a, b and c".
fn listed(mut parts: Vec<String>) -> String {
    let Some(last) = parts.pop() else {
        return String::new();
    };
    if parts.is_empty() {
        last
    } else {
        format!("{} and {last}", parts.join(", "))
    }
}

/// The first few of `names`, and how many more there are with `unlisted`.
fn named(names: &[&str], unlisted: usize) -> String {
    let mut shown = names
        .iter()
        .take(NAMED)
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let more = names.len().saturating_sub(NAMED) + unlisted;
    if more > 0 {
        shown.push(format!("{more} more"));
    }
    listed(shown)
}

/// What the confirmation of one worktree's deletion says about it: what stays
/// and is saved, then what is lost for good.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Consequences {
    pub(super) kept: Vec<String>,
    pub(super) lost: Vec<String>,
}

/// The branch that can go with the worktree: every commit on it is also
/// somewhere else. One that landed on itself, as the default branch does on
/// its remote, is what work lands on and stays.
pub(super) fn landed_branch(review: &Review) -> Option<&str> {
    let inspection = review
        .inspection()
        .filter(|inspection| inspection.verdict == Verdict::Landed)?;
    inspection.branch.as_deref().filter(|branch| {
        inspection
            .landed_in
            .as_deref()
            .is_none_or(|landed| !crate::repository::is_ref_of_branch(landed, branch))
    })
}

/// Whether `answer` has nothing for the person to read or choose before the
/// worktree goes: no work that isn't on a branch, no ignored files that may be
/// theirs, nothing stashed, no discard to undo, no agent at work, no terminal,
/// no refusal, and no branch that could go too. This names all that is fine, so
/// whatever else a review may come to say has to be shown first.
pub(super) fn nothing_to_show(answer: &Answer) -> bool {
    let Answer::Reviewed(review) = answer else {
        return false;
    };
    let Review {
        content: Content::Inspected(inspection),
        merged_pull_request: _,
        // They stay on the branch.
        unpushed: _,
        sessions,
        judgement:
            Some(Judgement {
                stash: None,
                discarded: None,
                // These are about a branch that could go.
                elsewhere: _,
                base_of: _,
                unread: _,
                disposable: _,
            }),
    } = &**review
    else {
        return false;
    };
    let crate::worktree_content::Inspection {
        path: _,
        branch: _,
        head: _,
        verdict,
        landed_in: _,
        staged,
        modified,
        untracked,
        untracked_bytes: _,
        filtered,
        nested,
        ignored: _,
        ignored_total: _,
        token,
    } = inspection;
    *verdict == Verdict::CommitsKept
        && [staged, modified, untracked].into_iter().all(|n| *n == 0)
        && filtered.is_empty()
        && nested.is_empty()
        && notable_ignored(inspection, disposable(review)).is_none()
        && token.is_some()
        && sessions
            .iter()
            .all(|session| session.kind == SessionKind::Chat && !session.working)
}

/// Whether the branch goes too unless the person says otherwise: its pull
/// request merged at the very commit the worktree is on, and nothing speaks for
/// keeping it.
pub(super) fn deletes_branch_by_default(review: &Review) -> bool {
    review.merged_pull_request.is_some()
        && landed_branch(review).is_some()
        && branch_doubts(review).is_empty()
}

/// What speaks for keeping a branch that could go, a line each. Only a person
/// who saw it may tick such a branch.
pub(super) fn branch_doubts(review: &Review) -> Vec<String> {
    match &review.judgement {
        Some(judgement) => judgement.reasons(),
        None => vec![UNJUDGED.to_owned()],
    }
}

/// Whether the service that made `review` is from before [`Judgement`]. One
/// of a folder that is gone never has any.
pub(super) fn unjudged(review: &Review) -> bool {
    review.judgement.is_none() && review.inspection().is_some()
}

/// The ignored folders that tools fill again, as the project lists them. None
/// while its list isn't known, so whatever is ignored counts as the person's.
fn disposable(review: &Review) -> &[String] {
    review
        .judgement
        .as_ref()
        .and_then(|judgement| judgement.disposable.as_deref())
        .unwrap_or_default()
}

/// Where a worktree's consequences are told.
#[derive(Debug, Clone, Copy)]
pub(super) enum Telling {
    /// In the question about it alone, which keeps what stays to one line.
    /// `branch_offered` leaves the branch to the control that asks about it.
    Alone { branch_offered: bool },
    /// In a group's list, which tells the worktrees apart.
    Listed,
}

pub(super) fn consequences(review: &Review, telling: Telling) -> Consequences {
    let mut said = Consequences::default();
    let inspection = match &review.content {
        Content::Inspected(inspection) | Content::WithDiscards { inspection, .. } => inspection,
        Content::Missing { branch, .. } | Content::Disconnected { branch, .. } => {
            said.kept.push(match branch {
                Some(branch) => format!(
                    "Its folder isn't there. This removes Git's record of it and keeps the \
                     branch {branch}."
                ),
                None => "Its folder isn't there. This removes Git's record of it.".to_owned(),
            });
            said.lost.push(
                if matches!(review.content, Content::Disconnected { .. }) {
                    "It may be on a disk that isn't connected. If so, cancel and connect the \
                     disk: Git needs the record to use it again."
                } else {
                    "If you moved the folder or its disk isn't connected, cancel: Git needs the \
                     record to use it again."
                }
                .to_owned(),
            );
            return said;
        }
    };
    let landed = (inspection.verdict == Verdict::Landed)
        .then(
            || match (review.merged_pull_request, &inspection.landed_in) {
                (Some(number), _) => Some(format!("merged in #{number}")),
                (None, Some(target)) => Some(format!("already in {}", short_ref(target))),
                (None, None) => None,
            },
        )
        .flatten();
    match telling {
        Telling::Alone { branch_offered } => {
            // What a snapshot keeps that the branch doesn't.
            let saved = match inspection.verdict {
                Verdict::Unsaved { unreachable, .. } => {
                    let changes =
                        inspection.staged + inspection.modified + inspection.untracked > 0;
                    match (changes, unreachable) {
                        (true, true) => Some("changes and commits that are on no branch"),
                        (true, false) => Some("changes"),
                        (false, true) => Some("commits that are on no branch"),
                        (false, false) => None,
                    }
                }
                _ => None,
            };
            // One line for all that stays.
            said.kept.extend(match (&inspection.branch, landed, saved) {
                // Why it is offered; the control beside this asks about the
                // branch.
                (Some(_), Some(landed), None) if branch_offered => {
                    Some(format!("Its work is {landed}."))
                }
                (Some(branch), _, Some(saved)) => Some(format!(
                    "The branch {branch} is kept, and the {saved} are saved in a Git snapshot."
                )),
                (Some(branch), _, None) => Some(format!("The branch {branch} is kept.")),
                (None, _, Some(saved)) => Some(format!("The {saved} are saved in a Git snapshot.")),
                (None, Some(landed), None) => Some(format!("Its work is {landed}.")),
                (None, None, None) => None,
            });
        }
        Telling::Listed => {
            let unpushed = review
                .unpushed
                .filter(|commits| *commits > 0 && landed.is_none())
                .map(|commits| count(commits as usize, "commit", "commits"));
            said.kept
                .extend(match (&inspection.branch, landed, unpushed) {
                    (Some(branch), Some(landed), _) => Some(format!(
                        "Its work is {landed}. The branch {branch} is kept."
                    )),
                    (Some(branch), None, Some(commits)) => Some(format!(
                        "The branch {branch} is kept, with {commits} not pushed."
                    )),
                    (Some(branch), None, None) => Some(format!("The branch {branch} is kept.")),
                    (None, Some(landed), _) => Some(format!("Its work is {landed}.")),
                    (None, None, _) => None,
                });
            if let Verdict::Unsaved { unreachable, .. } = inspection.verdict {
                let mut saved = [
                    (inspection.staged, "staged change", "staged changes"),
                    (inspection.modified, "changed file", "changed files"),
                    (inspection.untracked, "new file", "new files"),
                ]
                .into_iter()
                .filter(|(n, _, _)| *n > 0)
                .map(|(n, one, many)| count(n as usize, one, many))
                .collect::<Vec<_>>();
                if unreachable {
                    saved.push("commits that are on no branch".to_owned());
                }
                if !saved.is_empty() {
                    said.kept
                        .push(format!("Saved in a Git snapshot first: {}.", listed(saved)));
                }
            }
        }
    }
    // The control that asks about the branch says it otherwise.
    if !matches!(
        telling,
        Telling::Alone {
            branch_offered: true
        }
    ) {
        said.kept
            .extend(review.judgement.as_ref().and_then(Judgement::stashed));
    }
    let names = |all: &[String]| named(&all.iter().map(String::as_str).collect::<Vec<_>>(), 0);
    match inspection.nested.as_slice() {
        [] => {}
        [one] => said.lost.push(format!(
            "The Git repository inside it, {one}, can't be saved and will be lost."
        )),
        several => said.lost.push(format!(
            "The Git repositories inside it, {}, can't be saved and will be lost.",
            names(several)
        )),
    }
    if !inspection.filtered.is_empty() {
        said.lost.push(format!(
            "Git doesn't store all of {}. What it leaves out will be lost.",
            names(&inspection.filtered)
        ));
    }
    if let Some(ignored) = notable_ignored(inspection, disposable(review)) {
        said.lost.push(ignored);
    }
    if let Content::WithDiscards { discarded, .. } = &review.content {
        said.lost.push(discarded.clone());
    }
    said
}

/// The ignored files a person may have made, leaving out folders that tools
/// fill again.
fn notable_ignored(
    inspection: &crate::worktree_content::Inspection,
    disposable: &[String],
) -> Option<String> {
    // Only the first entries are listed; what the rest are is unknown.
    let (notable, unlisted) = crate::repository::ignored_beyond(
        disposable,
        &inspection.ignored,
        inspection.ignored_total,
    );
    if notable.is_empty() && unlisted > 0 {
        return Some(format!(
            "{} will be lost.",
            count(unlisted, "more ignored file", "more ignored files")
        ));
    }
    (!notable.is_empty())
        .then(|| format!("Ignored files will be lost: {}.", named(&notable, unlisted)))
}

/// The names of all ignored files, those a person may have made first, since
/// tools make the others again.
fn left_out(
    inspection: &crate::worktree_content::Inspection,
    disposable: &[String],
) -> Option<String> {
    let total = inspection.ignored_total as usize;
    if total == 0 {
        return None;
    }
    let (mut names, _) = crate::repository::ignored_beyond(
        disposable,
        &inspection.ignored,
        inspection.ignored_total,
    );
    for entry in &inspection.ignored {
        if !names.contains(&entry.path.as_str()) {
            names.push(&entry.path);
        }
    }
    Some(named(
        &names,
        total.saturating_sub(inspection.ignored.len()),
    ))
}

fn short_ref(name: &str) -> &str {
    ["refs/remotes/", "refs/heads/", "refs/tags/"]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .unwrap_or(name)
}

/// What deleting several worktrees together saves and loses, in total, when
/// open candidates were filed from `shared` of them. The group's list says it
/// of each.
pub(super) fn group_consequences<'a>(
    reviews: impl Iterator<Item = &'a Review>,
    shared: usize,
) -> Consequences {
    let (mut saved, mut unpushed, mut ignored, mut missing) = (0, 0, 0, 0);
    let (mut stashed, mut discarded) = (0, 0);
    for review in reviews {
        let Some(inspection) = review.inspection() else {
            missing += 1;
            continue;
        };
        saved += usize::from(Saved::from_review(review, None).is_some());
        // Without a branch to stay on, commits are part of what is saved.
        unpushed += usize::from(
            inspection.verdict != Verdict::Landed
                && inspection.branch.is_some()
                && review.unpushed.is_some_and(|commits| commits > 0),
        );
        ignored += usize::from(notable_ignored(inspection, disposable(review)).is_some());
        discarded += usize::from(matches!(review.content, Content::WithDiscards { .. }));
        if let Some(judgement) = &review.judgement {
            stashed += usize::from(judgement.stash.is_some());
        }
    }
    let has = |n: usize, what: &str| {
        format!(
            "{n} of these worktrees {} {what}",
            if n == 1 { "has" } else { "have" }
        )
    };
    let mut said = Consequences::default();
    if missing > 0 {
        said.lost.push(format!(
            "{} If you moved one or its disk isn't connected, cancel.",
            if missing == 1 {
                "The folder of 1 of these worktrees isn't there.".to_owned()
            } else {
                format!("The folders of {missing} of these worktrees aren't there.")
            }
        ));
    }
    if ignored > 0 {
        said.lost.push(format!(
            "{} that will be lost, named above.",
            has(ignored, "ignored files")
        ));
    }
    if discarded > 0 {
        said.lost.push(format!(
            "{} that Undo can't put back afterwards, named above.",
            has(discarded, "discarded files")
        ));
    }
    if shared > 0 {
        said.lost.push(format!(
            "{}, named above.",
            has(shared, "work still open as a candidate")
        ));
    }
    if unpushed > 0 {
        said.kept.push(format!(
            "{}, which stay on {}.",
            has(unpushed, "commits not pushed"),
            if unpushed == 1 {
                "its branch"
            } else {
                "their branches"
            }
        ));
    }
    if saved > 0 {
        said.kept.push(format!(
            "{}, which Git snapshots save first.",
            has(saved, "unsaved work")
        ));
    }
    if stashed > 0 {
        said.kept.push(format!(
            "{}, named above.",
            has(stashed, "a stash to check")
        ));
    }
    said
}

/// What a deletion says about the agents it stops in the middle of a turn, of
/// which this window can name those in `names`.
pub(super) fn stopped_agents(names: &[&str], working: usize) -> Option<String> {
    let mut said = match working {
        0 => return None,
        1 => "1 agent is still working and will be stopped".to_owned(),
        n => format!("{n} agents are still working and will be stopped"),
    };
    if !names.is_empty() {
        said.push_str(": ");
        said.push_str(&named(names, working.saturating_sub(names.len())));
    }
    said.push('.');
    Some(said)
}

/// The sessions a deletion closes.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ClosedSessions {
    pub(super) closed: Option<String>,
    /// Whether terminals are among them, whose programs stop with them.
    pub(super) terminals: bool,
    /// The agents among them it stops in the middle of a turn.
    pub(super) stopped: Option<String>,
}

/// Why a worktree holds up a group's deletion although it could go on its
/// own, where the loss is spelled out.
pub(super) const NEEDS_ITS_OWN_CONFIRMATION: &str =
    "Some of its files can't be saved first, so it has to be deleted on its own.";

impl Cagents {
    fn open_card_titles(&self, matches: impl Fn(&CardState) -> bool) -> Vec<&str> {
        self.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && matches(card))
            .map(|card| self.card_display_title(card))
            .collect()
    }

    /// What deleting channels says about the agents on `cards`, which are in
    /// the middle of a turn.
    pub(super) fn stopped_cards(&self, cards: &[CardId]) -> Option<String> {
        stopped_agents(
            &self.open_card_titles(|card| cards.contains(&card.id)),
            cards.len(),
        )
    }

    /// What a deletion closes: the sessions the daemon hosts there, and the
    /// chats and terminals this window shows there without one.
    pub(super) fn deletion_sessions(
        &self,
        paths: &[&Path],
        reviews: &[&Review],
        place: &str,
    ) -> ClosedSessions {
        let mut sessions = self.worktree_card_sessions(paths);
        let mut working = HashSet::new();
        for session in reviews.iter().flat_map(|review| &review.sessions) {
            sessions.insert(session.id, session.kind);
            if session.working {
                working.insert(session.id);
            }
        }
        let of = |kind| sessions.values().filter(|other| **other == kind).count();
        let (chats, terminals) = (of(SessionKind::Chat), of(SessionKind::Terminal));
        let mut parts = Vec::new();
        if terminals > 0 {
            parts.push(count(terminals, "terminal", "terminals"));
        }
        if chats > 0 {
            parts.push(count(chats, "chat", "chats"));
        }
        let names = self.open_card_titles(|card| {
            let session = match &card.kind {
                CardKind::Terminal(session) => session.id,
                CardKind::Chat(session) => session.id,
                _ => return false,
            };
            working.contains(&session)
        });
        ClosedSessions {
            closed: (!parts.is_empty())
                .then(|| format!("This closes {} in {place}.", listed(parts))),
            terminals: terminals > 0,
            stopped: stopped_agents(&names, working.len()),
        }
    }
}

/// What a device from before reviews keeps and loses, which its check
/// doesn't detail.
pub(super) fn older_device_note(several: bool) -> String {
    format!(
        "Ignored files such as .env will be lost. {} keeps a worktree with uncommitted changes \
         or new files. Branches are kept, and terminals and chats in {} are closed.",
        project_ui::device_label(),
        if several {
            "these worktrees"
        } else {
            "this worktree"
        }
    )
}

/// A worktree a finished deletion removed, as its notice names it.
#[derive(Debug, Clone)]
pub(super) struct Gone {
    pub(super) project: ProjectId,
    /// Its name in the sidebar.
    pub(super) label: String,
    pub(super) branch: BranchOutcome,
    /// The snapshot of what it held. A worktree made and deleted again has
    /// the same name, but another snapshot.
    pub(super) snapshot: Option<String>,
}

/// How the window reports that `latest` is gone, together with the `earlier`
/// ones deleted alongside it and what any of them `saved`. Several finish one
/// after another, so each report is of all of them so far. What went wrong is
/// of the latest alone.
pub(super) fn report(
    earlier: &[Gone],
    latest: &Gone,
    saved: &[(String, Saved)],
) -> TransientNotice {
    let label = &latest.label;
    let problem = match &latest.branch {
        BranchOutcome::DeletionFailed(error) => Some(format!(
            "Deleted worktree {label}, but its branch was kept: {}.",
            error.trim_end_matches('.')
        )),
        BranchOutcome::Unknown => Some(format!(
            "Deleted worktree {label}, but cagents couldn't confirm that its branch was too."
        )),
        BranchOutcome::Kept | BranchOutcome::Unstated | BranchOutcome::Deleted => None,
    };
    if let Some(problem) = problem {
        return with_retrieval(TransientNotice::warning(Raised::Asked, problem), saved);
    }
    let deleted = if earlier.is_empty() {
        match latest.branch {
            BranchOutcome::Deleted => format!("Deleted worktree {label} and its branch."),
            BranchOutcome::Kept if saved.is_empty() => {
                format!("Deleted worktree {label}; branch kept.")
            }
            _ => format!("Deleted worktree {label}."),
        }
    } else {
        let all = || earlier.iter().chain([latest]);
        let labels: Vec<_> = all().map(|gone| gone.label.as_str()).collect();
        let (n, names) = (labels.len(), named(&labels, 0));
        let branches = all()
            .filter(|gone| gone.branch == BranchOutcome::Deleted)
            .count();
        let kept = all().all(|gone| {
            matches!(
                gone.branch,
                BranchOutcome::Kept | BranchOutcome::DeletionFailed(_)
            )
        });
        if branches == n {
            format!("Deleted {n} worktrees and their branches: {names}.")
        } else if branches > 0 {
            format!(
                "Deleted {n} worktrees: {names}. {} deleted too.",
                count(branches, "branch was", "branches were")
            )
        } else if saved.is_empty() && kept {
            format!("Deleted {n} worktrees: {names}; branches kept.")
        } else {
            format!("Deleted {n} worktrees: {names}.")
        }
    };
    let message = match saved {
        [] => deleted,
        [(label, one)] => {
            // Named already when it is the only one.
            let alone = earlier.is_empty() && *label == latest.label;
            let from = if alone {
                String::new()
            } else {
                format!(" from {label}")
            };
            let kept = match one.held {
                Held::Changes => format!("Unsaved changes{from} are"),
                Held::Work => format!("Unsaved work{from} is"),
                Held::Remainder => {
                    let whose = if alone { "it" } else { label.as_str() };
                    format!("What Git could save of {whose} is")
                }
                Held::MovedAwayFrom => {
                    let whose = if alone { "it" } else { label.as_str() };
                    format!("Commits {whose} had moved away from are")
                }
            };
            format!("{deleted} {kept} in a Git snapshot.")
        }
        several => {
            let n = several.len();
            let unsaved = several.iter().filter(|(_, saved)| saved.unsaved()).count();
            let kept = if several
                .iter()
                .any(|(_, saved)| saved.held == Held::Remainder)
            {
                format!("What Git could save of {n} of them is")
            } else if unsaved == n {
                format!("Unsaved work from {n} of them is")
            } else if unsaved == 0 {
                format!("Commits {n} of them had moved away from are")
            } else {
                format!("Work from {n} of them is")
            };
            format!("{deleted} {kept} in Git snapshots.")
        }
    };
    let notice = TransientNotice::success(Raised::Asked, message);
    if saved.is_empty() {
        // The next report names these too, so it takes this one's place.
        notice.with_key(NoticeKey::WorktreesDeleted)
    } else {
        with_retrieval(notice, saved)
    }
}

/// How a command reaches the snapshots of the computer this window shows, from
/// wherever it is run.
pub(super) fn program() -> String {
    // A device's name may start with a dash.
    crate::device::selected().map_or_else(
        || "cagents".to_owned(),
        |device| format!("cagents --device={}", device.name),
    )
}

/// Adds how to get back what finished deletions saved, which no later notice
/// may drop.
pub(super) fn with_retrieval(
    notice: TransientNotice,
    saved: &[(String, Saved)],
) -> TransientNotice {
    let lines = |heading: &str, line: &dyn Fn(&Saved) -> Option<String>| {
        let lines = saved
            .iter()
            .filter_map(|(label, saved)| Some(format!("\n{label}: {}", line(saved)?)))
            .collect::<String>();
        (!lines.is_empty()).then(|| format!("{heading}{lines}"))
    };
    let program = program();
    let details = [
        lines("To bring a worktree back, run:", &|saved| {
            let refname = saved.refname.as_ref()?;
            let name = refname.rsplit('/').next().unwrap_or(refname);
            Some(format!("{program} work restore {name}"))
        }),
        lines(
            &format!("To find these snapshots, run {program} work snapshots:"),
            &|saved| {
                saved
                    .refname
                    .is_none()
                    .then(|| "its name was lost with the connection".into())
            },
        ),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    if details.is_empty() {
        notice
    } else {
        notice.with_details(details.join("\n")).until_dismissed()
    }
}

#[cfg(test)]
mod tests;
