//! What a pull request from a checkout's branch would send, and sending it.

use cagents::{
    github::{GitHubRepoKey, is_ssh_alias, remote_for_repository, remote_repository_key},
    repository::{
        CancellationToken, HeadState, HistoryRevision, MutationFailure, NoPushPlace, Oid,
        ProcessFailureKind, PushOutcome, PushPlace, PushPreview, PushRequest, RemoteBranch,
        RemoteRefRecord, RepositoryReply, RepositoryRequest, RepositorySnapshot, SnapshotOptions,
        SnapshotRead, TrackingState, ValidatedBranchName, ValidatedRefName, WorkRange,
        force_push_command, push_place, remote_branch,
    },
};
use std::path::PathBuf;

/// A checkout's branch as a pull request would have it. What isn't known is
/// empty.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PullRequestBranch {
    /// As GitHub names it: `owner:branch` from a fork.
    pub head: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub sends: Sends,
    /// What is sent, or why nothing is, for the person.
    pub line: Option<String>,
    /// `line` for a base other than `base`, which the count in it is about.
    pub uncounted: Option<String>,
    /// The remote was asked what it has, and didn't say.
    pub unanswered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Sends {
    #[default]
    Nothing,
    /// Nothing, and there is nothing to propose from `head` into `base`.
    Blocked,
    /// The branch, which GitHub lacks.
    Publish(BranchPush),
    /// The branch's newest commits, which GitHub lacks.
    More(BranchPush),
}

/// A push of exactly the commit that was shown, to where that was shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchPush {
    pub request: PushRequest,
    pub commit: Oid,
    /// What the remote's name stood for. It may hold what signs in there.
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotPublished {
    Refused(Box<MutationFailure>),
    /// The remote may or may not have it.
    Unknown {
        cause: String,
        timed_out: bool,
    },
}

/// Where the branch would be pushed, and what is there.
struct Destination {
    remote: String,
    branch: String,
    address: String,
    /// The commit the remote's branch was last seen at.
    at: Option<Oid>,
    /// It is the repository the pull request goes to.
    same: bool,
    /// The default branch there, if it was asked and is that repository.
    default: Option<String>,
    /// The repository as the address names it, for the person.
    shown: String,
    head: String,
}

impl PullRequestBranch {
    fn blocked(mut self, line: String) -> Self {
        self.sends = Sends::Blocked;
        self.line = Some(line);
        self
    }

    fn kept(mut self, name: &str, why: &str) -> Self {
        self.line = Some(format!("This doesn't publish {name}: {why}."));
        self
    }
}

/// What a pull request into `repository` from `name`, the branch checked out
/// in `worktree`, would send. `gone` says GitHub was found to lack the branch,
/// whatever is tracked here.
pub fn read_pull_request_branch(
    worktree: PathBuf,
    name: &str,
    repository: &GitHubRepoKey,
    gone: bool,
    cancellation: &CancellationToken,
    ask: impl Fn(RepositoryRequest, &CancellationToken) -> Result<RepositoryReply, String>,
) -> Result<PullRequestBranch, String> {
    let ask = |request: RepositoryRequest| ask(request, cancellation);
    let branch = ValidatedBranchName::parse(name).map_err(|error| error.to_string())?;
    // Asked first, as the newest of these: a device that knows it knows all.
    let configured = ask(RepositoryRequest::PushRemote {
        worktree: worktree.clone(),
        branch: branch.clone(),
    })?
    .into_push_remote()?;
    let read = ask(RepositoryRequest::Snapshot {
        worktree: worktree.clone(),
        options: SnapshotOptions {
            untracked_changes: false,
            untracked_files: false,
        },
        previous: None,
        files: false,
        ignored: false,
    })?
    .into_snapshot()?;
    let SnapshotRead::Changed { snapshot, .. } = read else {
        return Err("the checkout's state is missing".into());
    };
    let snapshot = *snapshot;
    let mut found = PullRequestBranch {
        head: name.to_owned(),
        ..Default::default()
    };
    let commit = match &snapshot.status.head {
        HeadState::Branch { name: on, oid } if on == name => {
            Oid::parse_object(oid.clone()).map_err(|error| error.to_string())?
        }
        HeadState::Unborn { branch: Some(on) } if on == name => {
            return Ok(found.blocked(format!(
                "{name} has no commits yet. Commit your changes first."
            )));
        }
        _ => {
            let why = match &snapshot.operation {
                Some(operation) => {
                    format!("a {} is under way. Finish it first", operation.kind.noun())
                }
                None => "the worktree isn't on it any more. Close this and open it again".into(),
            };
            return Ok(found.kept(name, &why));
        }
    };

    let listed = remote_for_repository(&snapshot.remotes, repository);
    let destination = match push_place(&snapshot, &branch, configured.as_deref()) {
        Err(why) => Err(no_place(why).to_owned()),
        Ok(place) => {
            let request = PushRequest {
                worktree: worktree.clone(),
                branch,
                target: place.target.clone(),
            };
            // Nothing here says it in a repository that was pushed but never
            // cloned or fetched.
            let default_branch = [Some(place.remote.as_str()), listed.as_deref()]
                .into_iter()
                .flatten()
                .all(|remote| snapshot.remote_head(remote).is_none());
            let preview = ask(RepositoryRequest::PushPreview {
                request: request.clone(),
                commit: commit.clone(),
                default_branch,
            })?
            .into_push_preview()?;
            found.unanswered =
                preview.address.is_some() && preview.branch == RemoteBranch::Unanswered;
            destination(
                &snapshot,
                repository,
                listed.as_deref(),
                place,
                preview,
                gone,
            )
            .map(|to| (request, to))
        }
    };

    let base_remote = match (&listed, &destination) {
        (Some(remote), _) => Some(remote.as_str()),
        (None, Ok((_, to))) => Some(to.remote.as_str()),
        (None, Err(_)) => None,
    };
    // A fork's `main` can go into its parent's, no branch into itself.
    let into_itself = match &destination {
        Ok((_, to)) => to.same,
        Err(_) => true,
    };
    let default = match &destination {
        Ok((_, to)) => to.default.as_deref(),
        Err(_) => None,
    };
    let base = base_remote
        .and_then(|remote| base_on(&snapshot, remote, default, into_itself.then_some(name)));
    let between = |from: &Oid, to: &Oid| -> Result<Option<WorkRange>, String> {
        ask(RepositoryRequest::WorkRange {
            worktree: worktree.clone(),
            base: HistoryRevision::Object { oid: from.clone() },
            head: HistoryRevision::Object { oid: to.clone() },
        })?
        .into_work_range()
    };
    // The branch's own commits, with what they are compared with.
    let own = match base {
        Some(base) => between(&base.oid, &commit)?.map(|range| (base, range)),
        None => None,
    };
    if let Some(base) = base {
        found.base = base.branch.clone();
    }
    if let Some((_, range)) = &own {
        (found.title, found.body) = range.described();
    }

    let (request, to) = match destination {
        Ok(destination) => destination,
        Err(why) => return Ok(found.kept(name, &why)),
    };
    found.head = to.head;
    if own
        .as_ref()
        .is_some_and(|(_, range)| range.merge_base == commit)
        && to.at.as_ref().is_none_or(|at| *at == commit)
    {
        let line = format!(
            "{name} has no commits that {} doesn't have. Commit your changes first.",
            found.base
        );
        return Ok(found.blocked(line));
    }
    if to.at.as_ref() == Some(&commit) {
        return Ok(found);
    }

    // Changes pushes to and pulls from the branch this one follows, wherever Git
    // would push it. For one that follows none it suggests `origin`.
    let follows_there = upstream(&snapshot, name).is_some_and(|follows| {
        follows.as_str() == format!("refs/remotes/{}/{}", to.remote, to.branch)
    });
    let there = if follows_there {
        "in Changes".to_owned()
    } else {
        format!("to {} in a terminal", to.shown)
    };
    let unsure =
        format!("cagents can't tell whether it is the branch work lands on. Push it {there} first");

    // Two remotes can name one repository, and only one of them may know this.
    let defaults: Vec<String> = [Some(to.remote.as_str()), listed.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|remote| snapshot.remote_head(remote))
        .filter_map(|head| remote_branch(&snapshot.remotes, head))
        .map(|(_, branch)| branch)
        .chain(to.default)
        .collect();
    let ahead = match &to.at {
        Some(at) => between(at, &commit)?,
        None => None,
    };
    let behind = ahead
        .as_ref()
        .is_some_and(|ahead| ahead.merge_base == commit);
    // Also not a fork's: a repository that was renamed or transferred still
    // takes what is pushed to its old address, and looks like one.
    let lands = defaults.contains(&to.branch) || matches!(to.branch.as_str(), "main" | "master");
    if behind {
        let newer = format!("GitHub has newer commits of {name}");
        if lands && to.same && own.is_none() {
            found.base = name.to_owned();
            return Ok(found.blocked(format!("{newer}, and it has none of its own to propose.")));
        }
        found.line = Some(format!("{newer}. The pull request will include them."));
        return Ok(found);
    }
    if lands {
        let why = if to.same {
            "it is the branch work lands on. Put your commits on a branch of their own first: \
             choose New worktree from this branch… in the worktree's menu"
                .to_owned()
        } else {
            format!(
                "work may land on it. If {} is your fork, push it {there} first",
                to.shown
            )
        };
        return Ok(found.kept(name, &why));
    }

    let push = BranchPush {
        request,
        commit: commit.clone(),
        address: to.address,
    };
    let Some(at) = &to.at else {
        if let Some((remote, follows)) = other_upstream(&snapshot, &found.base, &defaults, name) {
            let why = format!(
                "it follows {remote}/{follows}. If that is its name on GitHub, use {follows} as \
                 the head branch. If not, publish it in a terminal first"
            );
            return Ok(found.kept(name, &why));
        }
        // The first branch a repository gets becomes its default. A fork that
        // wasn't fetched yet has its parent's.
        if !snapshot.remote_refs.iter().any(|known| {
            known.remote == to.remote || listed.as_deref() == Some(known.remote.as_str())
        }) {
            let from = if snapshot.remotes.len() == 1 {
                "from Changes"
            } else {
                "in a terminal"
            };
            let why = format!(
                "no branch of {} is known here. Publish its main branch {from} first, or fetch",
                to.shown
            );
            return Ok(found.kept(name, &why));
        }
        // What another remote has by this name can be the default there, and so
        // in the repository this goes to. Without a base here, the default is
        // one that was never fetched, and may be this.
        if !gone
            && defaults.is_empty()
            && (base.is_none()
                || snapshot
                    .remote_refs
                    .iter()
                    .any(|known| known.branch == to.branch))
        {
            return Ok(found.kept(name, &unsure));
        }
        let (what, more) = match &own {
            Some((base, range)) => (
                count(range, None).map(|commits| format!("its {commits}")),
                along(&snapshot, base, range, None, &commit, between)?,
            ),
            None => (None, " How many commits that sends isn't known.".to_owned()),
        };
        let line = |what: &str| {
            format!(
                "{name} isn't on GitHub yet. This publishes {what} to {} first.{more}",
                to.shown
            )
        };
        found.line = Some(line(what.as_deref().unwrap_or("it")));
        found.uncounted = Some(line("it"));
        found.sends = Sends::Publish(push);
        return Ok(found);
    };
    match ahead {
        Some(ahead) if ahead.merge_base == *at => {
            // A branch GitHub lacks can't be its default; one it has can.
            if defaults.is_empty() {
                return Ok(found.kept(name, &unsure));
            }
            let more = match &own {
                Some((base, range)) => {
                    along(&snapshot, base, range, Some((at, &ahead)), &commit, between)?
                }
                None => String::new(),
            };
            let line = |what: &str| {
                format!(
                    "GitHub doesn't have the newest commits of {name}. This pushes {what} to {} \
                     first.{more}",
                    to.shown
                )
            };
            let what = count(&ahead, own.as_ref().map(|(_, range)| range));
            found.line = Some(line(what.as_deref().unwrap_or("them")));
            found.uncounted = Some(line("them"));
            found.sends = Sends::More(push);
        }
        _ if follows_there && snapshot.upstream_replaced > 0 => {
            // As Changes has it.
            let others = matches!(
                snapshot.status.tracking,
                TrackingState::Compared { behind, .. } if behind > snapshot.upstream_replaced
            );
            // The remote may have been asked since the numbers were read. A
            // command would name a commit they don't count to.
            let counted = upstream(&snapshot, name).is_some_and(|follows| {
                snapshot
                    .remote_refs
                    .iter()
                    .any(|known| known.name == *follows && known.oid == *at)
            });
            let command = if counted {
                force_push_command(&push.request.branch, &push.request.target, at).ok()
            } else {
                None
            };
            let replace = if others {
                let replace = match command {
                    Some(command) => format!("run “{command}”"),
                    None => format!("replace what {} has", to.shown),
                };
                format!(
                    "It also has commits from elsewhere. In a terminal, cherry-pick those unless \
                     you have already, then {replace}"
                )
            } else {
                let replacing = match command {
                    Some(command) => format!("In a terminal, “{command}”"),
                    None => "Replacing them in a terminal".to_owned(),
                };
                format!("{replacing} sends yours and deletes those there, whoever made them")
            };
            let why = format!(
                "{} still has commits that {name} replaced, as an amend or rebase does, and the \
                 pull request is made from those. Pulling would bring them back. {replace}",
                to.shown
            );
            return Ok(found.kept(name, &why));
        }
        _ => {
            let pull = if follows_there {
                "pull in Changes"
            } else {
                "bring those in or replace them in a terminal"
            };
            let why = format!(
                "{} has commits of it that aren't here, and the pull request is made from those. \
                 To send yours, {pull} first",
                to.shown
            );
            return Ok(found.kept(name, &why));
        }
    }
    Ok(found)
}

fn no_place(why: NoPushPlace) -> &'static str {
    match why {
        NoPushPlace::NoRemote => "the project has no remote",
        NoPushPlace::NotARemote | NoPushPlace::UnusableName => {
            "it is set to be pushed somewhere cagents can't use"
        }
        NoPushPlace::SeveralRemotes => {
            "the project has several remotes. Publish it once in Changes to choose one"
        }
    }
}

/// What a push to `place` meets; `Err` says why there is none. The address
/// itself is never said, as it may hold a password. `listed` is the remote
/// that is spelled as `repository`.
fn destination(
    snapshot: &RepositorySnapshot,
    repository: &GitHubRepoKey,
    listed: Option<&str>,
    place: PushPlace,
    preview: PushPreview,
    gone: bool,
) -> Result<Destination, String> {
    let PushPlace { remote, branch, .. } = place;
    let Some(address) = preview.address else {
        return Err(format!("{remote} doesn't push to one address"));
    };
    let elsewhere = format!("{remote} isn't on {}", repository.host);
    let Some(key) = remote_repository_key(&address) else {
        return Err(elsewhere);
    };
    // An alias counts where no remote is spelled as GitHub does, or where Git
    // makes this one's spelling into the alias, to fetch from it too.
    let same = key.same_repository(repository)
        || (is_ssh_alias(&address, repository)
            && listed.is_none_or(|listed| listed == remote && !preview.elsewhere));
    if !same && key.authority() != repository.authority() {
        return Err(elsewhere);
    }
    // gh takes the only remote for the repository, under the name it has now,
    // unless the person chose a fork's parent, which gh notes as its name.
    let renamed = listed.is_none()
        && !preview.elsewhere
        && matches!(snapshot.remotes.as_slice(), [only]
            if only.gh_resolved.as_deref().is_none_or(|chosen| chosen == "base"));
    let same = same || renamed;
    let at = match preview.branch {
        _ if gone => None,
        RemoteBranch::Tracked => snapshot
            .remote_refs
            .iter()
            .find(|known| known.remote == remote && known.branch == branch)
            .map(|known| known.oid.clone()),
        RemoteBranch::At(oid) => Some(oid),
        RemoteBranch::Absent => None,
        RemoteBranch::Unanswered => {
            return Err(format!("{remote} didn't say whether it has this branch"));
        }
    };
    let head = if same {
        branch.clone()
    } else {
        format!("{}:{branch}", key.owner)
    };
    Ok(Destination {
        remote,
        branch,
        address,
        at,
        same,
        default: preview.default_branch.filter(|_| same),
        shown: format!("{}/{}", key.owner, key.name),
        head,
    })
}

/// The branch of `remote` that work from here goes into, if it has it.
/// `default` is what the remote itself said.
fn base_on<'a>(
    snapshot: &'a RepositorySnapshot,
    remote: &str,
    default: Option<&str>,
    own: Option<&str>,
) -> Option<&'a RemoteRefRecord> {
    let named = |name: &ValidatedRefName| short_name(snapshot, name);
    [
        snapshot.created_base.as_ref().and_then(named),
        snapshot.remote_head(remote).and_then(named),
        default.map(str::to_owned),
        Some("main".to_owned()),
        Some("master".to_owned()),
    ]
    .into_iter()
    .flatten()
    .filter(|name| Some(name.as_str()) != own)
    .find_map(|name| {
        snapshot
            .remote_refs
            .iter()
            .find(|known| known.remote == remote && known.branch == name)
    })
}

/// `topic` for `refs/heads/topic` and `refs/remotes/origin/topic`.
fn short_name(snapshot: &RepositorySnapshot, name: &ValidatedRefName) -> Option<String> {
    match name.as_str().strip_prefix("refs/heads/") {
        Some(name) => Some(name.to_owned()),
        None => remote_branch(&snapshot.remotes, name).map(|(_, branch)| branch),
    }
}

/// The remote branch that `name` follows.
fn upstream<'a>(snapshot: &'a RepositorySnapshot, name: &str) -> Option<&'a ValidatedRefName> {
    snapshot
        .local_refs
        .iter()
        .find(|local| local.name.as_str().strip_prefix("refs/heads/") == Some(name))?
        .upstream
        .as_ref()
}

/// The remote branch of another name that `name` follows, with its remote,
/// unless that is what it was started from or goes into.
fn other_upstream(
    snapshot: &RepositorySnapshot,
    base: &str,
    defaults: &[String],
    name: &str,
) -> Option<(String, String)> {
    let (remote, branch) = remote_branch(&snapshot.remotes, upstream(snapshot, name)?)?;
    let started = snapshot
        .created_base
        .as_ref()
        .and_then(|from| short_name(snapshot, from));
    let expected = [name, base, "main", "master"].contains(&branch.as_str())
        || defaults.contains(&branch)
        || started.as_ref() == Some(&branch);
    (!expected).then_some((remote, branch))
}

/// How many commits go, `None` for merges alone. `own` leaves out what was
/// only merged in from the base.
fn count(range: &WorkRange, own: Option<&WorkRange>) -> Option<String> {
    let listed = range.commits.len();
    if range.more_commits {
        return Some(match range.earlier_commits {
            Some(earlier) => format!("{} commits", listed as u64 + u64::from(earlier)),
            None => format!("more than {listed} commits"),
        });
    }
    let own = own.filter(|own| !own.more_commits);
    let sent = range
        .commits
        .iter()
        .filter(|commit| own.is_none_or(|own| lists(own, &commit.oid)))
        .count();
    match sent {
        0 => None,
        1 => Some("1 commit".into()),
        sent => Some(format!("{sent} commits")),
    }
}

fn lists(range: &WorkRange, oid: &Oid) -> bool {
    range.commits.iter().any(|commit| commit.oid == *oid)
}

/// Says whose other commits go along and aren't on GitHub: those of the branch
/// this one was started from, and of local branches that end inside what is
/// sent. `own` is what the branch adds to `base`, and `ahead` what it adds to
/// the commit the remote has it at.
fn along(
    snapshot: &RepositorySnapshot,
    base: &RemoteRefRecord,
    own: &WorkRange,
    ahead: Option<(&Oid, &WorkRange)>,
    commit: &Oid,
    between: impl Fn(&Oid, &Oid) -> Result<Option<WorkRange>, String>,
) -> Result<String, String> {
    let adds = |from: &Oid, tip: &Oid| -> Result<bool, String> {
        Ok(between(from, tip)?.is_some_and(|range| !range.commits.is_empty()))
    };
    // A merge isn't listed, though what it merged goes along.
    let sent = |tip: &Oid| -> Result<bool, String> {
        if lists(own, tip) && ahead.is_none_or(|(_, range)| lists(range, tip)) {
            return Ok(true);
        }
        Ok(adds(&base.oid, tip)?
            && match ahead {
                Some((at, _)) => adds(at, tip)?,
                None => true,
            })
    };
    let published = |name: &str, tip: &Oid| -> Result<bool, String> {
        if snapshot.remote_refs.iter().any(|known| known.oid == *tip) {
            return Ok(true);
        }
        for known in &snapshot.remote_refs {
            if known.branch == name
                && between(&known.oid, tip)?.is_some_and(|range| range.merge_base == *tip)
            {
                return Ok(true);
            }
        }
        Ok(false)
    };

    let mut names: Vec<&str> = Vec::new();
    // That one may have moved on since, so what the two share is what counts.
    if let Some(from) = &snapshot.created_base
        && let Some(name) = from.as_str().strip_prefix("refs/heads/")
        && name != base.branch
        && let Some(local) = snapshot.local_refs.iter().find(|local| local.name == *from)
        && let Some(shared) = between(&local.oid, commit)?.map(|range| range.merge_base)
        && sent(&shared)?
        && !published(name, &shared)?
    {
        names.push(name);
    }
    for local in &snapshot.local_refs {
        let name = local.name.short_name();
        let inside = own
            .commits
            .iter()
            .any(|commit| commit.oid == local.oid || commit.parents.contains(&local.oid));
        if !local.head
            && local.oid != *commit
            && inside
            && !names.contains(&name)
            && sent(&local.oid)?
            && !published(name, &local.oid)?
        {
            names.push(name);
        }
    }
    Ok(match names.as_slice() {
        [] => String::new(),
        [only] => format!(" That includes commits from {only} that aren't on GitHub."),
        [first, others @ ..] => format!(
            " That includes commits from {first} and {} other {} that aren't on GitHub.",
            others.len(),
            if others.len() == 1 {
                "branch"
            } else {
                "branches"
            }
        ),
    })
}

/// Pushes what was shown to where that was shown, and nothing committed since.
/// It tries once: one whose outcome isn't known is for the person to look at.
pub fn publish_branch(
    push: BranchPush,
    cancellation: &CancellationToken,
    ask: impl Fn(RepositoryRequest, &CancellationToken) -> Result<RepositoryReply, String>,
) -> Result<(), NotPublished> {
    let BranchPush {
        request,
        commit,
        address,
    } = push;
    let remote = request.target.remote().to_owned();
    let refused = |failure: MutationFailure| NotPublished::Refused(Box::new(failure));
    let rejected = |reason: String| refused(MutationFailure::Rejected { reason });
    // The push names the remote, which may stand for another address by now.
    let preview = ask(
        RepositoryRequest::PushPreview {
            request: request.clone(),
            commit: commit.clone(),
            default_branch: false,
        },
        cancellation,
    )
    .and_then(RepositoryReply::into_push_preview)
    .map_err(rejected)?;
    if preview.address.as_ref() != Some(&address) {
        return Err(rejected(format!(
            "{remote} pushes to another address than the one shown"
        )));
    }
    let fetch = RepositoryRequest::Fetch {
        worktree: request.worktree.clone(),
        remote,
    };
    let answer = ask(
        RepositoryRequest::PushCommit { request, commit },
        cancellation,
    )
    .and_then(RepositoryReply::into_push);
    match answer {
        // A warning is about following the branch, not about the push.
        Ok(PushOutcome::Pushed { .. }) => Ok(()),
        Ok(PushOutcome::NotPushed { failure }) => {
            // Git doesn't note the commits it was refused for, so the next
            // read would offer the same push again.
            if let MutationFailure::Process(process) = &failure
                && process.output_lines().iter().any(|line| {
                    line.ends_with("(fetch first)") || line.ends_with("(non-fast-forward)")
                })
            {
                let _ = ask(fetch, cancellation);
            }
            Err(refused(failure))
        }
        Ok(PushOutcome::OutcomeUnknown { failure }) => Err(NotPublished::Unknown {
            timed_out: matches!(&failure, MutationFailure::Process(process)
                if process.kind == ProcessFailureKind::TimedOut),
            cause: failure.to_string(),
        }),
        Err(cause) => Err(NotPublished::Unknown {
            cause,
            timed_out: false,
        }),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
