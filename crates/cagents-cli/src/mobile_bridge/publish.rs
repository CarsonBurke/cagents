//! Committing, pushing and opening a pull request from the phone
//! ([`api::Feature::Publish`]).
//!
//! Each step is first an offer that says all it would do: which files, where
//! to, into what. The phone sends back the offer's `seen`, and the step is
//! judged again from the checkout as it is by then, so that what is carried
//! out is what the person was shown or nothing. A repeat of a step that was
//! done, as after a lost answer, no longer matches its offer and does nothing.
//!
//! Nothing here forces, resets, merges or pushes to the branch work lands on.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use cagents_mobile_api as api;
use serde::Serialize;
use sha2::{Digest, Sha256};

use cagents::{
    control::{ControlClient, ControlError},
    digest::hex,
    github::{
        CreatePullRequestRequest, CreationRefusal, GitHubAvailability, PullRequestCreationOutcome,
        remote_repository_key, shown_address,
    },
    repository::{
        ChangeArea, ChangeKind, ChangedPath, CommitOutcome, CommitRequest, MutationFailure,
        MutationOutcome, NoPushPlace, Oid, PathSelection, PushOutcome, PushPlace, PushRequest,
        PushTarget, RemoteBranch, RemoteRecord, RepoPath, RepositoryReply, RepositoryRequest,
        RepositorySnapshot, ShownCheckout, StageRequest, UNREADABLE_REQUEST, UnstageRequest,
        ValidatedBranchName, WorkRange, git_remedy, push_place, remote_branch, split_remote,
        submodules_unpushed,
    },
    work::{Forge, PullRequestState},
};

use super::{
    bad_request,
    board::{
        self, MAX_FILES, Reader, Repository, object, unavailable, uncommitted_files, unexpected,
        unreachable_github, work_commit,
    },
    work,
};

/// Why a branch isn't pushed from the phone.
const LANDS_HERE: &str =
    "This is the branch the project's work lands on. Push it from the computer.";

/// The most of what a hook or Git said that a phone is sent, in characters.
const MAX_REASON: usize = 1_000;

/// How much of it is read for that.
const MAX_READ_REASON: usize = 64 * 1024;

/// Said after why nothing was committed, when what was staged for it couldn't
/// be unstaged.
const STILL_STAGED: &str = "\nIts files may still be staged.";

/// A step of a listed item, or what its steps are.
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Next {
        item: String,
    },
    Commit {
        item: String,
        seen: String,
        message: String,
        staged_only: bool,
    },
    Push {
        item: String,
        seen: String,
    },
    Open {
        item: String,
        seen: String,
        title: String,
        body: String,
        draft: bool,
    },
}

impl Request {
    /// The step `call` asks for; `None` for a call that isn't one of these.
    pub fn of(call: api::Call) -> Option<Self> {
        Some(match call {
            api::Call::ReadWorkNext { item } => Self::Next { item },
            api::Call::CommitWork {
                item,
                seen,
                message,
                staged_only,
            } => Self::Commit {
                item,
                seen,
                message,
                staged_only,
            },
            api::Call::PushWork { item, seen } => Self::Push { item, seen },
            api::Call::OpenPullRequest {
                item,
                seen,
                title,
                body,
                draft,
            } => Self::Open {
                item,
                seen,
                title,
                body,
                draft,
            },
            _ => return None,
        })
    }

    /// Whether it changes the repository or GitHub.
    pub fn changes(&self) -> bool {
        !matches!(self, Self::Next { .. })
    }

    pub fn opens_pull_request(&self) -> bool {
        matches!(self, Self::Open { .. })
    }

    fn item(&self) -> &str {
        match self {
            Self::Next { item }
            | Self::Commit { item, .. }
            | Self::Push { item, .. }
            | Self::Open { item, .. } => item,
        }
    }

    pub fn run(self, control: &mut ControlClient) -> Result<api::Reply, api::Error> {
        let board = board::read(control)?;
        self.answer(&board, control)
    }

    fn answer(
        self,
        board: &cagents::work::Board,
        repository: &mut (impl Repository + Change),
    ) -> Result<api::Reply, api::Error> {
        let mut steps = Steps {
            reader: Reader::of(board, self.item(), repository)?,
            destination: None,
        };
        let done = match self {
            Self::Next { .. } => {
                return Ok(api::Reply {
                    next: Some(Box::new(steps.next()?)),
                    ..Default::default()
                });
            }
            Self::Commit {
                seen,
                message,
                staged_only,
                ..
            } => steps.commit(&seen, message, staged_only)?,
            Self::Push { seen, .. } => steps.push(&seen)?,
            Self::Open {
                seen,
                title,
                body,
                draft,
                ..
            } => steps.open_pull_request(&seen, title, body, draft)?,
        };
        Ok(api::Reply {
            done: Some(Box::new(done)),
            ..Default::default()
        })
    }
}

/// What changes the computer's checkouts and GitHub: its daemon.
trait Change {
    /// Has `request` carried out. An answer that is lost leaves unknown
    /// whether it was, which `what` says.
    fn change(
        &mut self,
        request: RepositoryRequest,
        what: &str,
    ) -> Result<RepositoryReply, api::Error>;
}

impl Change for ControlClient {
    fn change(
        &mut self,
        request: RepositoryRequest,
        what: &str,
    ) -> Result<RepositoryReply, api::Error> {
        use cagents::device_service::{Operation, Reply};
        let request = serde_json::to_string(&request)
            .map_err(|error| unavailable(&format!("Couldn't ask for it: {error}")))?;
        match self.device_operation(Operation::Repository(request)) {
            Ok(Reply::Repository(reply)) => serde_json::from_str(&reply)
                .map_err(|error| unsure(what, &format!("its answer can't be read: {error}"))),
            Ok(_) => Err(unsure(
                what,
                "its background service answered something else",
            )),
            Err(error @ (ControlError::NotSent(_) | ControlError::Remote { .. })) => {
                Err(work::not_done(error))
            }
            Err(error) => Err(unsure(what, &error.to_string())),
        }
    }
}

/// `what` may or may not have been done.
fn unsure(what: &str, why: &str) -> api::Error {
    work::error(
        api::ErrorCode::OutcomeUnknown,
        &format!("The computer may or may not have {what}: {why}"),
    )
}

fn changed_since(what: &str) -> api::Error {
    bad_request(&format!(
        "Nothing was {what}: the work has changed since you looked. Look again first."
    ))
}

/// The checkout as it is now, on the branch the item is.
struct Standing {
    snapshot: RepositorySnapshot,
    worktree: PathBuf,
    branch: ValidatedBranchName,
    /// `None` before the branch's first commit.
    head: Option<Oid>,
    /// Whether `worktree` has the branch checked out, rather than being the
    /// project's checkout of another.
    checked_out: bool,
}

/// An offer and what carries it out; `Err` is why there is none, for the
/// person.
type Offered<T> = Result<Option<T>, String>;

struct Push {
    offer: api::PushOffer,
    request: PushRequest,
    head: Oid,
}

/// A [`PushPlace`], and what a push there would meet.
#[derive(Clone)]
struct Destination {
    target: PushTarget,
    remote: String,
    branch: String,
    /// The commit the remote's branch was last seen at.
    at: Option<Oid>,
    /// The one address Git sends it to, if there is one. It may hold what
    /// signs in there.
    address: Option<String>,
    /// That isn't where the remote is fetched from, so what the remote is
    /// known to have says nothing of it.
    elsewhere: bool,
    /// The submodules the push would be refused for.
    unpushed_submodules: Vec<String>,
}

/// What [`Steps::stage`] put in the index.
enum Staged {
    Nothing,
    /// These paths, each as the object it was right after; `None` is a
    /// deletion.
    These(BTreeMap<RepoPath, Option<String>>),
    Unknown,
}

struct Steps<'a, R> {
    reader: Reader<'a, R>,
    /// [`Self::destination`], once it was read.
    destination: Option<Result<Destination, String>>,
}

impl<R: Repository + Change> Steps<'_, R> {
    fn next(&mut self) -> Result<api::WorkNext, api::Error> {
        let mut next = api::WorkNext::default();
        let standing = match self.standing()? {
            Ok(standing) => standing,
            Err(blocked) => {
                next.blocked = Some(blocked);
                return Ok(next);
            }
        };
        next.commit = commit_offer(&standing);
        // What the later steps would meet not being known hides no earlier
        // one.
        let push = self.push_offer(&standing).unwrap_or_else(|error| {
            Err(format!(
                "Couldn't see whether this branch can be pushed: {}",
                error.message
            ))
        });
        let pushed = match push {
            Ok(Some(push)) => {
                next.push = Some(push.offer);
                false
            }
            Ok(None) => true,
            Err(blocked) => {
                next.blocked = Some(blocked);
                false
            }
        };
        if pushed {
            let offer = self.pull_request_offer(&standing).unwrap_or_else(|error| {
                Err(format!(
                    "Couldn't see whether a pull request can be opened: {}",
                    error.message
                ))
            });
            match offer {
                Ok(offer) => next.pull_request = offer.map(|(offer, _)| offer),
                Err(blocked) => next.blocked = Some(blocked),
            }
        }
        Ok(next)
    }

    fn standing(&mut self) -> Result<Result<Standing, String>, api::Error> {
        let item = self.reader.item;
        // The board also names the branch of a pull request that isn't here.
        let Some(branch) = item.head.as_ref().and(item.branch.as_deref()) else {
            return Ok(Err(if item.worktree.is_some() {
                "This worktree isn't on a branch. Ask its agent to make one."
            } else {
                "This branch isn't on the computer."
            }
            .into()));
        };
        let Ok(branch) = ValidatedBranchName::parse(branch) else {
            return Ok(Err(
                "The branch's name can't be used from the phone. Go on at the computer.".into(),
            ));
        };
        let worktree = self.reader.checkout()?;
        let snapshot = self.reader.snapshot()?;
        let checked_out = item.worktree.is_some();
        if checked_out {
            if snapshot.status.branch() != Some(branch.as_str()) {
                return Ok(Err("The worktree is on another branch now.".into()));
            }
            if let Some(operation) = &snapshot.operation {
                return Ok(Err(format!(
                    "A {} is unfinished in this worktree. Finish it on the computer, or ask its \
                     agent to.",
                    operation.kind.noun()
                )));
            }
            if snapshot.status.area(ChangeArea::Conflict).next().is_some() {
                return Ok(Err(
                    "Files in this worktree have conflicts. Resolve them on the computer, or ask \
                     its agent to."
                        .into(),
                ));
            }
        }
        let reference = branch.full_ref();
        let head = snapshot
            .local_refs
            .iter()
            .find(|local| local.name.as_str() == reference)
            .map(|local| local.oid.clone());
        Ok(Ok(Standing {
            snapshot,
            worktree,
            branch,
            head,
            checked_out,
        }))
    }

    /// Whether the branch is the one the project's work lands on.
    fn lands_here(&self, standing: &Standing) -> bool {
        self.reader.project.is_some_and(|project| {
            project.is_default_branch(standing.branch.as_str())
                || board::landing_branch(self.reader.item, project).is_some()
        })
    }

    /// Whether the branch's pull request was merged or closed with all of its
    /// commits. The main checkout stays on such a branch until somebody
    /// switches it.
    fn is_finished(&self, head: &Oid) -> bool {
        let item = self.reader.item;
        let here = item.head.as_ref().map(|here| here.oid.as_str());
        here == Some(head.as_str())
            && item.pull_request.as_ref().is_some_and(|pull_request| {
                pull_request.state != PullRequestState::Open && pull_request.contains_local_head
            })
    }

    /// The push that would bring the remote's branch up to this one.
    fn push_offer(&mut self, standing: &Standing) -> Result<Offered<Push>, api::Error> {
        let Some(head) = standing.head.clone() else {
            return Ok(Ok(None));
        };
        if self.lands_here(standing) {
            // Where it has nothing to push, nothing is said of pushing it.
            let own = self.own_range(&head)?;
            return Ok(if own.is_some_and(|range| range.merge_base != head) {
                Err(LANDS_HERE.into())
            } else {
                Ok(None)
            });
        }
        if self.is_finished(&head) {
            return Ok(Ok(None));
        }
        let destination = match self.destination(standing, &head)? {
            Ok(destination) => destination,
            Err(blocked) => return Ok(Err(blocked)),
        };
        if standing
            .snapshot
            .remote_head(&destination.remote)
            .is_some_and(|head| {
                remote_branch(&standing.snapshot.remotes, head)
                    .is_some_and(|(_, branch)| branch == destination.branch)
            })
        {
            return Ok(Err(LANDS_HERE.into()));
        }
        let (commits, more_commits, earlier_commits) = match &destination.at {
            Some(at) if *at == head => return Ok(Ok(None)),
            Some(at) => {
                let range = self.reader.range(object(at), object(&head))?;
                let Some(range) =
                    range.filter(|range| range.merge_base == *at || range.merge_base == head)
                else {
                    return Ok(Err(format!(
                        "{}/{} has commits this branch lacks. Pull them on the computer, or ask \
                         its agent to, then push.",
                        destination.remote, destination.branch
                    )));
                };
                if range.merge_base == head {
                    return Ok(Ok(None));
                }
                (range.commits, range.more_commits, range.earlier_commits)
            }
            None => {
                let own = self.own_range(&head)?;
                if own.as_ref().is_some_and(|range| range.merge_base == head) {
                    return Ok(Ok(None));
                }
                // Only what that remote is known to have stays behind: beside
                // the branch's own commits, those of a base it lacks go too.
                match self.unpublished(standing, &destination, &head)? {
                    Some(range) if range.merge_base == head => return Ok(Ok(None)),
                    Some(range) => (range.commits, range.more_commits, range.earlier_commits),
                    None => (
                        own.map(|range| range.commits).unwrap_or_default(),
                        true,
                        None,
                    ),
                }
            }
        };
        let Some(address) = &destination.address else {
            return Ok(Err(several_addresses(&destination.remote)));
        };
        if !destination.unpushed_submodules.is_empty() {
            return Ok(Err(format!(
                "{}.",
                submodules_unpushed(&destination.unpushed_submodules)
            )));
        }
        let mut offer = api::PushOffer {
            seen: String::new(),
            branch: standing.branch.as_str().to_owned(),
            commits: commits.into_iter().map(work_commit).collect(),
            more_commits,
            earlier_commits,
            address: shown_address(address),
            remote: destination.remote,
            remote_branch: destination.branch,
            creates: destination.at.is_none(),
        };
        offer.seen = digest(&("push", head.as_str(), &offer));
        Ok(Ok(Some(Push {
            offer,
            request: PushRequest {
                worktree: standing.worktree.clone(),
                branch: standing.branch.clone(),
                target: destination.target,
            },
            head,
        })))
    }

    /// Where a push of `head`, the branch's commit, goes; `Err` says for the
    /// person why nowhere. Read once for the request.
    fn destination(
        &mut self,
        standing: &Standing,
        head: &Oid,
    ) -> Result<Result<Destination, String>, api::Error> {
        if let Some(known) = &self.destination {
            return Ok(known.clone());
        }
        let read = match self.read_destination(standing, head) {
            // The daemon still running is from before it was asked this.
            Err(error) if error.message.contains(UNREADABLE_REQUEST) => {
                Err("Update cagents on this computer to push from the phone.".into())
            }
            read => read?,
        };
        Ok(self.destination.insert(read).clone())
    }

    fn read_destination(
        &mut self,
        standing: &Standing,
        head: &Oid,
    ) -> Result<Result<Destination, String>, api::Error> {
        let configured = self
            .reader
            .repository
            .ask(RepositoryRequest::PushRemote {
                worktree: standing.worktree.clone(),
                branch: standing.branch.clone(),
            })?
            .into_push_remote()
            .map_err(unexpected)?;
        let place = match push_place(&standing.snapshot, &standing.branch, configured.as_deref()) {
            Ok(place) => place,
            Err(why) => return Ok(Err(no_place(why))),
        };
        let PushPlace {
            target,
            remote,
            branch,
        } = place;
        let preview = self
            .reader
            .repository
            .ask(RepositoryRequest::PushPreview {
                request: PushRequest {
                    worktree: standing.worktree.clone(),
                    branch: standing.branch.clone(),
                    target: target.clone(),
                },
                commit: head.clone(),
                default_branch: false,
            })?
            .into_push_preview()
            .map_err(unexpected)?;
        let at = match preview.branch {
            RemoteBranch::Tracked => standing
                .snapshot
                .remote_refs
                .iter()
                .find(|record| record.remote == remote && record.branch == branch)
                .map(|record| record.oid.clone()),
            RemoteBranch::At(oid) => Some(oid),
            RemoteBranch::Absent => None,
            RemoteBranch::Unanswered if preview.address.is_none() => {
                return Ok(Err(several_addresses(&remote)));
            }
            RemoteBranch::Unanswered => {
                return Ok(Err(format!(
                    "{remote} didn't say whether it has this branch, so it can't be pushed now. \
                     Look again shortly."
                )));
            }
        };
        Ok(Ok(Destination {
            target,
            remote,
            branch,
            at,
            address: preview.address,
            elsewhere: preview.elsewhere,
            unpushed_submodules: preview.unpushed_submodules,
        }))
    }

    /// What `head` adds to the project's base as `destination` was last seen
    /// to have it; `None` where that isn't known.
    fn unpublished(
        &mut self,
        standing: &Standing,
        destination: &Destination,
        head: &Oid,
    ) -> Result<Option<WorkRange>, api::Error> {
        if destination.elsewhere {
            return Ok(None);
        }
        let remotes = &standing.snapshot.remotes;
        let Some(base) = self
            .reader
            .project
            .and_then(|project| project.base.as_deref())
            .map(|base| base_branch(remotes, base))
        else {
            return Ok(None);
        };
        let refs = &standing.snapshot.remote_refs;
        let Some(base) = refs
            .iter()
            .find(|record| record.remote == destination.remote && record.branch == base)
            .map(|record| record.oid.clone())
        else {
            return Ok(None);
        };
        self.reader.range(object(&base), object(head))
    }

    fn own_range(&mut self, head: &Oid) -> Result<Option<WorkRange>, api::Error> {
        self.reader.range_from_base(head)
    }

    /// The pull request for a branch whose commits the remote has.
    fn pull_request_offer(
        &mut self,
        standing: &Standing,
    ) -> Result<Offered<(api::PullRequestOffer, CreatePullRequestRequest)>, api::Error> {
        let (item, project) = (self.reader.item, self.reader.project);
        let (Some(head), Some(project)) = (standing.head.clone(), project) else {
            return Ok(Ok(None));
        };
        if matches!(project.forge, Forge::NotGitHub)
            || self.lands_here(standing)
            || self.is_finished(&head)
            || item
                .pull_request
                .as_ref()
                .is_some_and(|pull_request| pull_request.state == PullRequestState::Open)
        {
            return Ok(Ok(None));
        }
        let destination = match self.destination(standing, &head)? {
            Ok(destination) if destination.at.is_some() => destination,
            _ => return Ok(Ok(None)),
        };
        let Some(range) = self
            .own_range(&head)?
            .filter(|range| range.merge_base != range.head)
        else {
            return Ok(Ok(None));
        };
        let read = self
            .reader
            .repository
            .ask(RepositoryRequest::GitHub {
                worktree: standing.worktree.clone(),
                revalidate: false,
                branches: Vec::new(),
            })?
            .into_github()
            .map_err(unexpected)?;
        let repository = match &read.availability {
            GitHubAvailability::NotAssociated => return Ok(Ok(None)),
            availability => match availability.repository_key() {
                Some(key) => key.clone(),
                None => {
                    let reason = availability.guidance();
                    return Ok(Err(unreachable_github(&reason).unwrap_or(reason)));
                }
            },
        };
        let address = destination.address.or_else(|| {
            let remotes = &standing.snapshot.remotes;
            let remote = remotes
                .iter()
                .find(|remote| remote.name == destination.remote)?;
            remote.push_url.clone().or_else(|| remote.fetch_url.clone())
        });
        let Some(from) = address.as_deref().and_then(remote_repository_key) else {
            return Ok(Err(format!(
                "The branch is on {}, which isn't GitHub, so no pull request can be opened for it.",
                destination.remote
            )));
        };
        if !from.host.eq_ignore_ascii_case(&repository.host) || from.port != repository.port {
            return Ok(Err(format!(
                "The branch is on {}, which {} can't open a pull request from.",
                destination.remote, repository.host
            )));
        }
        let head_name = if from.same_repository(&repository) {
            destination.branch.clone()
        } else {
            format!("{}:{}", from.owner, destination.branch)
        };
        // The board may not have heard of one opened a moment ago.
        if let GitHubAvailability::Ready { pull_requests, .. } = &read.availability
            && let Some((open, _)) = pull_requests.iter().find(|(pull_request, _)| {
                pull_request.head_ref_name == destination.branch
                    && pull_request.work_state() == PullRequestState::Open
                    && pull_request
                        .head_repository_owner
                        .as_ref()
                        .is_none_or(|owner| owner.login.eq_ignore_ascii_case(&from.owner))
            })
        {
            return Ok(Err(format!(
                "This branch already has pull request #{}.",
                open.number
            )));
        }
        let Some(base) = project
            .base
            .as_deref()
            .map(|base| base_branch(&standing.snapshot.remotes, base))
        else {
            return Ok(Err(
                "The computer doesn't know which branch the project's work lands on.".into(),
            ));
        };
        let (title, body) = range.described();
        let mut offer = api::PullRequestOffer {
            seen: String::new(),
            repository: repository.gh_selector(),
            base: base.clone(),
            head: head_name.clone(),
            title,
            body,
        };
        offer.seen = digest(&("pull request", head.as_str(), &offer));
        Ok(Ok(Some((
            offer,
            CreatePullRequestRequest {
                repository,
                base,
                head: head_name,
                title: String::new(),
                body: String::new(),
                draft: false,
                labels: Vec::new(),
                reviewers: Vec::new(),
            },
        ))))
    }

    /// The checkout, to change it as an offer said.
    fn ready(&mut self) -> Result<Standing, api::Error> {
        self.standing()?.map_err(|blocked| unavailable(&blocked))
    }

    fn commit(
        &mut self,
        seen: &str,
        message: String,
        staged_only: bool,
    ) -> Result<api::WorkDone, api::Error> {
        if message.trim().is_empty() {
            return Err(bad_request("Say what the commit does first."));
        }
        let standing = self.ready()?;
        let Some(offer) = commit_offer(&standing).filter(|offer| offer.seen == seen) else {
            return Err(changed_since("committed"));
        };
        let status = &standing.snapshot.status;
        let mut staged = Staged::Nothing;
        let made = if staged_only {
            if offer.staged.is_empty() && offer.first_staged.is_none() {
                return Err(bad_request("Nothing is staged apart from the rest."));
            }
            let shown: Vec<_> = status.area(ChangeArea::Staged).cloned().collect();
            self.commit_staged(&standing, message, &shown)
        } else {
            self.stage(&standing, &status.entries, &mut staged)
                .and_then(|()| self.commit_staged(&standing, message, &status.entries))
        };
        made.map_err(|error| match error.code {
            // It may be under way still, with what is staged.
            api::ErrorCode::OutcomeUnknown => error,
            _ => self.put_back(&standing, staged, error),
        })
    }

    /// Commits what is staged, which the person was `shown`.
    fn commit_staged(
        &mut self,
        standing: &Standing,
        message: String,
        shown: &[ChangedPath],
    ) -> Result<api::WorkDone, api::Error> {
        let commit = RepositoryRequest::Commit {
            request: CommitRequest {
                worktree: standing.worktree.clone(),
                message,
            },
            amend: false,
            amends: None,
            shown: Some(ShownCheckout {
                head: standing.snapshot.status.head.clone(),
                operation: standing.snapshot.operation.as_ref().map(|now| now.kind),
            }),
        };
        let outcome = self
            .reader
            .repository
            .change(commit, "committed it")?
            .into_commit()
            .map_err(|error| unsure("committed it", &error))?;
        match outcome {
            CommitOutcome::Created { oid, warnings } => {
                let mut text = self.committed(standing, oid, shown);
                for warning in &warnings {
                    text.push_str(" Afterwards: ");
                    text.push_str(&reason(warning));
                }
                Ok(api::WorkDone { text, url: None })
            }
            CommitOutcome::NotCreated { failure } => Err(unavailable(&format!(
                "Nothing was committed: {}",
                reason(&failure)
            ))),
            CommitOutcome::OutcomeUnknown { failure } => {
                Err(unsure("committed it", &reason(&failure)))
            }
        }
    }

    /// Takes back out of the index what [`Self::stage`] put there for a
    /// commit that wasn't made, for the reason `error` gives, which also says
    /// what is staged otherwise than before. What was staged by anything else
    /// since stays, and so do the files themselves.
    fn put_back(
        &mut self,
        standing: &Standing,
        staged: Staged,
        mut error: api::Error,
    ) -> api::Error {
        let ours = match staged {
            Staged::Nothing => BTreeMap::new(),
            Staged::These(ours) => ours,
            Staged::Unknown => {
                error.message.push_str(STILL_STAGED);
                return error;
            }
        };
        let Ok(now) = self.reader.snapshot().map(|snapshot| snapshot.status) else {
            if !ours.is_empty() {
                error.message.push_str(STILL_STAGED);
            }
            return error;
        };
        let before = &standing.snapshot.status.entries;
        let had = staged_objects(before);
        let has = staged_objects(&now.entries);
        let (same, anew): (Vec<_>, Vec<_>) = ours
            .iter()
            .filter(|(path, _)| !had.contains_key(path))
            .filter_map(|(path, object)| Some((path, *has.get(path)? == object.as_deref())))
            .partition(|(_, same)| *same);
        if !same.is_empty() {
            let unstage = RepositoryRequest::Unstage(UnstageRequest {
                worktree: standing.worktree.clone(),
                selection: same
                    .into_iter()
                    .map(|(path, _)| PathSelection::new(path.clone()))
                    .collect(),
            });
            let unstaged = self
                .reader
                .repository
                .change(unstage, "unstaged the files")
                .is_ok_and(|reply| {
                    matches!(reply.into_mutation(), Ok(MutationOutcome::Applied { .. }))
                });
            if !unstaged {
                error.message.push_str(STILL_STAGED);
            }
        }
        let mut say = |n: usize, one: &str, more: &str| {
            if n > 0 {
                let files = count(n, "file");
                let rest = if n == 1 { one } else { more };
                error.message.push_str(&format!("\n{files} {rest}"));
            }
        };
        say(
            anew.len(),
            "was staged again meanwhile and stays staged.",
            "were staged again meanwhile and stay staged.",
        );
        // What was staged of a file that had changed since is gone from the
        // index: the whole of it is there instead, or nothing where it is
        // as in the last commit.
        let rest: BTreeSet<_> = now
            .entries
            .iter()
            .filter(|entry| entry.area != ChangeArea::Staged)
            .map(|entry| &entry.path)
            .collect();
        let whole = before
            .iter()
            .filter(|entry| entry.area != ChangeArea::Staged)
            .map(|entry| &entry.path)
            .filter(|path| had.contains_key(path) && has.contains_key(path) && !rest.contains(path))
            .count();
        say(
            whole,
            "staged in part before is staged whole now.",
            "staged in part before are staged whole now.",
        );
        let lost = had.keys().filter(|path| !has.contains_key(*path)).count();
        say(
            lost,
            "that was staged before isn't any more.",
            "that were staged before aren't any more.",
        );
        let others: Vec<_> = has
            .keys()
            .copied()
            .filter(|path| !had.contains_key(path) && !ours.contains_key(*path))
            .collect();
        if let Some(others) = first_and_more(&others) {
            error
                .message
                .push_str(&format!("\nAlso staged meanwhile: {others}."));
        }
        error
    }

    /// What the commit `oid` has, from the commit itself: Git commits what is
    /// staged once its hooks are done, which an agent at work in the checkout
    /// or a hook may have added to since the person was `shown` it.
    fn committed(&mut self, standing: &Standing, oid: Oid, shown: &[ChangedPath]) -> String {
        let branch = standing.branch.as_str();
        let read = RepositoryRequest::CommitFiles {
            worktree: standing.worktree.clone(),
            oid,
            parent: standing.head.clone(),
        };
        let Ok(RepositoryReply::Files(files)) = self.reader.repository.ask(read) else {
            return format!("Committed to {branch}.");
        };
        let mut text = format!("Committed {} to {branch}.", count(files.len(), "file"));
        let shown = paths(shown);
        let unseen: Vec<_> = files
            .iter()
            .map(|file| &file.path)
            .filter(|path| !shown.contains(path))
            .collect();
        if let Some(unseen) = first_and_more(&unseen) {
            text.push_str(&format!(
                " {unseen} went with it too, staged while the commit was being made."
            ));
        }
        text
    }

    /// Stages every change of `entries`, and makes sure nothing else is
    /// staged besides: an agent may be at work in the checkout. `ours` is told
    /// what that put in the index, whether or not this succeeds.
    fn stage(
        &mut self,
        standing: &Standing,
        entries: &[ChangedPath],
        ours: &mut Staged,
    ) -> Result<(), api::Error> {
        let selection: Vec<_> = entries
            .iter()
            .filter(|entry| entry.area != ChangeArea::Staged)
            .map(PathSelection::from_changed_path)
            .collect();
        if selection.is_empty() {
            return Ok(());
        }
        let stage = RepositoryRequest::Stage(StageRequest {
            worktree: standing.worktree.clone(),
            selection,
        });
        let outcome = self
            .reader
            .repository
            .change(stage, "staged the files")?
            .into_mutation()
            .map_err(|error| unsure("staged the files", &error))?;
        let (applied, failure) = match outcome {
            MutationOutcome::Applied { paths } => (paths, None),
            MutationOutcome::PartiallyApplied { paths, failures } => {
                (paths, failures.into_iter().next())
            }
            MutationOutcome::NotApplied { failure } => (Vec::new(), Some(failure)),
            MutationOutcome::OutcomeUnknown { failure } => {
                *ours = Staged::Unknown;
                (Vec::new(), Some(failure))
            }
        };
        let now = if applied.is_empty() {
            None
        } else {
            // Until the index is read, what is in it now isn't known.
            *ours = Staged::Unknown;
            let now = self.reader.snapshot().map(|snapshot| snapshot.status);
            if let Ok(now) = &now {
                let objects = staged_objects(&now.entries);
                *ours = Staged::These(
                    applied
                        .into_iter()
                        .filter_map(|path| {
                            let object = objects.get(&path)?.map(str::to_owned);
                            Some((path, object))
                        })
                        .collect(),
                );
            }
            Some(now)
        };
        if let Some(failure) = failure {
            return Err(unavailable(&format!(
                "Nothing was committed: {}",
                reason(&failure)
            )));
        }
        let shown = paths(entries);
        let now = match now {
            Some(now) => now?,
            None => self.reader.snapshot()?.status,
        };
        let staged: Vec<_> = now.area(ChangeArea::Staged).cloned().collect();
        if now.branch() != Some(standing.branch.as_str()) || !paths(&staged).is_subset(&shown) {
            return Err(changed_since("committed"));
        }
        Ok(())
    }

    fn push(&mut self, seen: &str) -> Result<api::WorkDone, api::Error> {
        let standing = self.ready()?;
        let push = self
            .push_offer(&standing)?
            .map_err(|blocked| unavailable(&blocked))?
            .filter(|push| push.offer.seen == seen)
            .ok_or_else(|| changed_since("pushed"))?;
        let outcome = self
            .reader
            .repository
            .change(
                RepositoryRequest::PushCommit {
                    request: push.request,
                    commit: push.head,
                },
                "pushed it",
            )?
            .into_push()
            .map_err(|error| unsure("pushed it", &error))?;
        let place = format!("{}/{}", push.offer.remote, push.offer.remote_branch);
        match outcome {
            PushOutcome::Pushed { warnings, .. } => Ok(api::WorkDone {
                text: match warnings.first() {
                    None => format!("Pushed to {place}."),
                    Some(warning) => format!(
                        "Pushed to {place}, but the computer's branch isn't linked to it yet. Publish it from the computer to link it.\n\n{}",
                        reason(warning)
                    ),
                },
                url: None,
            }),
            PushOutcome::NotPushed { failure } => Err(unavailable(&format!(
                "Nothing was pushed: {}",
                reason(&failure)
            ))),
            PushOutcome::OutcomeUnknown { failure } => Err(unsure("pushed it", &reason(&failure))),
        }
    }

    fn open_pull_request(
        &mut self,
        seen: &str,
        title: String,
        body: String,
        draft: bool,
    ) -> Result<api::WorkDone, api::Error> {
        let standing = self.ready()?;
        let title = title.trim().to_owned();
        if title.is_empty() {
            return Err(bad_request("Give the pull request a title first."));
        }
        // One whose commits aren't all pushed would leave some out.
        if self
            .push_offer(&standing)?
            .map_err(|blocked| unavailable(&blocked))?
            .is_some()
        {
            return Err(changed_since("opened"));
        }
        let (_, request) = self
            .pull_request_offer(&standing)?
            .map_err(|blocked| unavailable(&blocked))?
            .filter(|(offer, _)| offer.seen == seen)
            .ok_or_else(|| changed_since("opened"))?;
        let request = CreatePullRequestRequest {
            title,
            body,
            draft,
            ..request
        };
        request
            .validate()
            .map_err(|error| bad_request(&error.to_string()))?;
        let create = RepositoryRequest::CreatePullRequest {
            worktree: standing.worktree,
            request,
        };
        const OPENED: &str = "opened the pull request";
        let refused = |reason: String| {
            let reason = unreachable_github(&reason).unwrap_or(reason);
            unavailable(&format!("The pull request wasn't opened: {reason}"))
        };
        let answer = self.reader.repository.change(create, OPENED)?;
        let RepositoryReply::PullRequestCreated(outcome) = answer else {
            return Err(unsure(
                OPENED,
                "its background service answered something else",
            ));
        };
        // gh never ran.
        match outcome.map_err(refused)? {
            PullRequestCreationOutcome::Created { key, url, .. } => Ok(api::WorkDone {
                text: format!("Opened pull request #{}.", key.number),
                url: Some(url.into()),
            }),
            PullRequestCreationOutcome::NotCreated { failure, .. } => {
                Err(refused(match CreationRefusal::of(&failure) {
                    // gh puts the link on a line of its own, which the detail
                    // leaves out.
                    Some(CreationRefusal::AlreadyOpen { url: Some(url) }) => {
                        format!("This branch already has an open pull request: {url}")
                    }
                    _ => failure.reported_detail(),
                }))
            }
            PullRequestCreationOutcome::OutcomeUnknown { failure } => {
                Err(unsure(OPENED, &failure.reported_detail()))
            }
        }
    }
}

/// Why the branch is pushed nowhere from the phone.
fn no_place(why: NoPushPlace) -> String {
    match why {
        NoPushPlace::NoRemote => "The project has no remote to push to.",
        NoPushPlace::NotARemote => {
            "This branch is set to be pushed to something that isn't one of the project's \
             remotes. Push it from the computer."
        }
        NoPushPlace::UnusableName => {
            "The branch's name can't be used from the phone. Go on at the computer."
        }
        NoPushPlace::SeveralRemotes => {
            "The project has several remotes. Push this branch once from the computer to choose \
             one."
        }
    }
    .into()
}

fn several_addresses(remote: &str) -> String {
    format!("{remote} doesn't push to one address. Push this branch from the computer.")
}

/// The commit of everything changed in the checkout.
fn commit_offer(standing: &Standing) -> Option<api::CommitOffer> {
    let entries = &standing.snapshot.status.entries;
    if !standing.checked_out || entries.is_empty() {
        return None;
    }
    let mut files = uncommitted_files(entries);
    let staged: Vec<_> = standing
        .snapshot
        .status
        .area(ChangeArea::Staged)
        .cloned()
        .collect();
    let mut staged = if staged.len() < entries.len() {
        uncommitted_files(&staged)
    } else {
        Vec::new()
    };
    let more_files = hold(&mut files);
    let first_staged = match hold(&mut staged) {
        0 => None,
        more_files => Some(api::FirstStaged {
            files: std::mem::take(&mut staged),
            more_files,
        }),
    };
    let head = standing.head.as_ref().map(Oid::as_str);
    Some(api::CommitOffer {
        seen: digest(&("commit", standing.branch.as_str(), head, entries)),
        branch: standing.branch.as_str().to_owned(),
        files,
        more_files,
        staged,
        first_staged,
    })
}

/// Holds `files` to [`MAX_FILES`], and says how many that leaves out.
fn hold(files: &mut Vec<api::FileChange>) -> u32 {
    let more = files.len().saturating_sub(MAX_FILES);
    files.truncate(MAX_FILES);
    u32::try_from(more).unwrap_or(u32::MAX)
}

/// Every path `entries` change, both of a rename's.
fn paths(entries: &[ChangedPath]) -> BTreeSet<&RepoPath> {
    entries
        .iter()
        .flat_map(|entry| {
            let from = entry
                .old_path
                .as_ref()
                .filter(|_| entry.kind == ChangeKind::Renamed);
            [Some(&entry.path), from]
        })
        .flatten()
        .collect()
}

/// The object each path `entries` have staged is staged as, `None` for one
/// that is deleted.
fn staged_objects(entries: &[ChangedPath]) -> BTreeMap<&RepoPath, Option<&str>> {
    entries
        .iter()
        .filter(|entry| entry.area == ChangeArea::Staged)
        .flat_map(|entry| {
            let from = entry
                .old_path
                .as_ref()
                .filter(|_| entry.kind == ChangeKind::Renamed)
                .map(|path| (path, None));
            from.into_iter()
                .chain([(&entry.path, entry.index_oid.as_deref())])
        })
        .collect()
}

fn digest(of: &impl Serialize) -> String {
    let bytes = serde_json::to_vec(of).expect("an offer is plain data");
    hex(&Sha256::digest(bytes)[..16])
}

/// The project's base as its repository names it: `main` for `origin/main`.
fn base_branch(remotes: &[RemoteRecord], base: &str) -> String {
    split_remote(remotes, base).map_or_else(|| base.to_owned(), |(_, branch)| branch)
}

/// Why Git didn't do it, with what a hook said, which is what the person has
/// to act on.
fn reason(failure: &MutationFailure) -> String {
    match failure {
        MutationFailure::Process(process) => {
            let said = process.stderr_excerpt(MAX_READ_REASON);
            let said = if said.trim().is_empty() {
                process.reported_detail()
            } else {
                ending(&said)
            };
            match git_remedy(process) {
                Some(remedy) => format!("{remedy}\n\n{said}"),
                None => said,
            }
        }
        failure => failure.to_string(),
    }
}

/// The end of what was said, from a line's start where one is there: what a
/// hook failed on comes last.
fn ending(said: &str) -> String {
    let said = said.trim_end();
    let Some((start, _)) = said.char_indices().rev().nth(MAX_REASON - 1) else {
        return said.to_owned();
    };
    if start == 0 {
        return said.to_owned();
    }
    let end = &said[start..];
    let end = end.split_once('\n').map_or(end, |(_, whole)| whole);
    format!("…\n{end}")
}

/// The first of `paths` by its name, and how many more there are.
fn first_and_more(paths: &[&RepoPath]) -> Option<String> {
    let (first, others) = paths.split_first()?;
    Some(match others.len() {
        0 => first.display().into_owned(),
        more => format!("{} and {}", first.display(), count(more, "more file")),
    })
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod tests;
