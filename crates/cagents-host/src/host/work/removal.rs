//! Removing a card's worktree without losing work. A plan inspects the
//! worktree's content; a removal installs the worktree's reservation, checks
//! that nothing runs there, and removes it behind the cleanup fences once its
//! content is still what the accepted plan judged.
mod analysis;
mod branch;
mod clearing;
pub(in crate::host) mod deletion;
pub(in crate::host) mod discards;
mod generated;
mod judgement;
mod landing;
pub(super) mod record;
pub(in crate::host) mod restore;

use std::path::{Path, PathBuf};

use analysis::ContentError;
pub(super) use clearing::Stays;
pub(super) use generated::handmade;
pub(super) use landing::several_repositories;

use super::{Handle, SharedHost, agent_execution, forge};
use crate::{
    repository::{CancellationToken, WorktreeRecord},
    work::{Item, Keep, Removal, RemovalPlan, Removed, SavedSnapshot, Scope},
    worktree_cleanup::{Survey, WRITTEN_MEANWHILE},
    worktree_content::{self, FINISHED_REFS, Inspection, SNAPSHOT_REFS, Verdict},
    worktree_deletion::Judgement,
};

/// What [`Handle::forge_snapshot`] knows of a project.
type PullRequests = Result<Option<std::sync::Arc<forge::Snapshot>>, &'static str>;
const UNREAD: &str = "its pull requests haven't been read";

const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
pub(super) const CHANGED: &str =
    "The worktree changed since its removal plan; review the new plan and retry";
/// Removal reads and deletes branches by their UTF-8 name, so it refuses one
/// whose name has other bytes rather than act on a lossy look-alike.
const INVALID_BRANCH_NAME: &str = "This branch's name is not valid UTF-8; remove it with Git";

/// What the way out costs when the commits a worktree moved away from can't be
/// kept.
const DISCARDING: &str = "removes it without them and without anything unsaved in it. To keep \
     that, commit it on a branch first.";

/// A card's worktree, with what its content is judged against.
pub(super) struct Subject {
    pub(super) item: Item,
    request: worktree_content::Request,
    merged_pull_request: Option<u64>,
}

/// Who answers for a removal.
#[derive(Clone, Copy)]
pub(super) enum Care<'a> {
    /// A person who saw its plan.
    Accepted,
    /// Nobody: this must still allow it once nothing new can start in the
    /// worktree, and Git's own check for changed and untracked files has to
    /// agree. It goes only while all in it is as this found it.
    Unattended {
        allows: &'a dyn Fn() -> Result<Survey, String>,
        /// The last word before its files start to go, which nothing stops
        /// then.
        begins: &'a dyn Fn() -> Result<(), String>,
        /// Stops it until `begins` returned.
        cancellation: &'a CancellationToken,
    },
}

impl Handle {
    pub(super) fn removal_plan(
        &self,
        host: &SharedHost,
        scope: &Scope,
        name: &str,
        fetch: bool,
    ) -> Result<RemovalPlan, String> {
        let subject = self.subject(host, scope, name)?;
        if fetch {
            self.fetch(&subject.request.path)?;
        }
        let cancellation = &self.0.cancellation;
        let inspection =
            analysis::inspect(&subject.request, cancellation).map_err(|error| error.to_string())?;
        match restore::lock_of(&subject.item.project, &inspection, cancellation)? {
            Some(locked) => Err(locked),
            None => Ok(subject.plan(inspection)),
        }
    }

    /// [`Self::removal_plan`] with what the plan itself can't say.
    pub(in crate::host) fn judged_removal_plan(
        &self,
        host: &SharedHost,
        scope: &Scope,
        name: &str,
        fetch: bool,
    ) -> Result<(RemovalPlan, Judgement), String> {
        let plan = self.removal_plan(host, scope, name, fetch)?;
        let mut judgement = judgement::judge(
            &self.forge_snapshot(&plan.project),
            &plan.inspection,
            &self.0.cancellation,
        );
        judgement.discarded = discards::ensure_none(&plan.inspection.path).err();
        Ok((plan, judgement))
    }

    /// The pull requests last read of `project`: `None` when it isn't on
    /// GitHub, and an error while it is and none have been read.
    fn forge_snapshot(&self, project: &Path) -> PullRequests {
        let shared = self.shared();
        let tracked = shared.projects.get(project).ok_or(UNREAD)?;
        match &tracked.snapshot {
            Some(snapshot) => Ok(Some(snapshot.clone())),
            None if tracked.forge == crate::work::Forge::NotGitHub => Ok(None),
            None => Err(UNREAD),
        }
    }

    pub(super) fn remove(&self, host: &SharedHost, removal: &Removal) -> Result<Removed, String> {
        let subject = self.subject(host, &removal.scope, &removal.item)?;
        self.remove_judged(host, &subject, removal, Care::Accepted)
    }

    /// Removes the worktree of `subject` as `removal` asks, if it still is
    /// what the plan with its token judged.
    pub(super) fn remove_judged(
        &self,
        host: &SharedHost,
        subject: &Subject,
        removal: &Removal,
        care: Care<'_>,
    ) -> Result<Removed, String> {
        use crate::worktree_cleanup::{FencedTarget, remove_fenced, survey_unless};
        let request = &subject.request;
        let cancellation = match care {
            Care::Accepted => &self.0.cancellation,
            Care::Unattended { cancellation, .. } => cancellation,
        };
        // From here no session starts inside the worktree.
        let reservation = super::super::worktree_removal::Reservation::install(host, &request.path)
            .map_err(|error| error.message)?;
        if reservation.path() != request.path {
            return Err(CHANGED.into());
        }
        reservation.ensure_unoccupied(host)?;
        reservation.ensure_no_processes()?;
        let allowed = match care {
            Care::Accepted => None,
            Care::Unattended { allows, .. } => Some(allows()?),
        };
        let inspection =
            analysis::inspect(request, cancellation).map_err(|error| error.to_string())?;
        if inspection.token.as_deref() != Some(removal.token.as_str()) {
            return Err(CHANGED.into());
        }
        let branch = inspection.branch.clone();
        let head = inspection.head.clone();
        // Work the plan found saved needs no snapshot, whatever was asked.
        let keep = match (removal.keep, &inspection.verdict) {
            (Keep::Snapshot, Verdict::Unsaved { .. }) | (Keep::Discard, _) => removal.keep,
            (Keep::Snapshot | Keep::Nothing, _) => Keep::Nothing,
        };
        subject
            .plan(inspection)
            .permits(removal.keep, removal.delete_branch)?;
        let target = FencedTarget::capture(&subject.item.project, &request.path, branch.clone())?;
        if !reservation.protects(target.checkout()) {
            return Err(CHANGED.into());
        }
        // Nobody saw a plan, so what goes is always written down.
        let record = matches!(care, Care::Unattended { .. });
        let mut snapshot = None;
        let mut checked = Err(CHANGED.into());
        let removed = remove_fenced(
            target,
            || reservation.ensure_unoccupied(host),
            || {
                // The reservation, not control admission, keeps sessions out,
                // and holds off a daemon upgrade or shutdown until it is over.
                reservation.read_undisturbed(|| {
                    let found =
                        survey_unless(&request.path, std::time::SystemTime::now(), cancellation)?;
                    // The token doesn't bind what is in ignored folders.
                    if allowed.is_some_and(|allowed| allowed != found) {
                        return Err(WRITTEN_MEANWHILE.into());
                    }
                    checked = Ok(found);
                    if removal.keep != Keep::Discard {
                        discards::ensure_none(&request.path).map_err(|reason| match care {
                            Care::Accepted => format!(
                                "Removal is refused: {reason}. To keep such files, put them back \
                                 with Undo first. `--discard` removes the worktree without them \
                                 and without anything unsaved in it."
                            ),
                            Care::Unattended { .. } => reason,
                        })?;
                    }
                    confirm_content(
                        request,
                        &removal.token,
                        keep,
                        record,
                        !removal.delete_branch,
                        &mut snapshot,
                        cancellation,
                    )
                    .map_err(|error| match error {
                        ContentError::Changed => CHANGED.into(),
                        ContentError::Abandoned(_) if matches!(care, Care::Accepted) => {
                            format!("{error}. `--discard` {DISCARDING}")
                        }
                        error => error.to_string(),
                    })
                })?;
                if let Care::Unattended { begins, .. } = care {
                    begins()?;
                }
                checked
            },
            |aside| super::super::worktree_removal::ensure_left(aside, &[]),
            matches!(care, Care::Accepted),
        );
        if let Err(error) = removed {
            // What stopped it may be that the daemon is about to stop.
            let cancellation = &CancellationToken::new();
            let snapshot = snapshot.filter(|snapshot| {
                keep == Keep::Snapshot || !forget_in(&request.path, snapshot, cancellation)
            });
            return Err(match snapshot {
                Some(snapshot) => format!(
                    "{}. What it held is also saved in {}",
                    error.trim_end_matches('.'),
                    snapshot.refname
                ),
                None => error,
            });
        }
        // The reservation protects the Git removal itself. Compaction checks
        // liveness and rechecks scope ownership in its own transaction.
        drop(reservation);
        let mut removed = Removed {
            project: subject.item.project.clone(),
            path: request.path.clone(),
            snapshot,
            deleted_branch: None,
            branch_error: None,
        };
        if removal.delete_branch
            && let Some(branch) = branch
        {
            let base_of = self
                .forge_snapshot(&subject.item.project)
                .ok()
                .flatten()
                .and_then(|snapshot| snapshot.merging_into(&branch));
            let deleted = match base_of {
                // More is still to come into it.
                Some(number) => Err(format!("open pull request #{number} merges into {branch}")),
                None => branch::delete_landed(
                    &subject.item.project,
                    &branch,
                    head.as_deref(),
                    cancellation,
                ),
            };
            match deleted {
                Ok(()) => removed.deleted_branch = Some(branch),
                Err(error) => removed.branch_error = Some(error),
            }
        }
        if let Err(error) = compact_removed_view(host, &subject.item.project, &request.path) {
            tracing::warn!(%error, path = %request.path.display(), "the removed worktree's view was not compacted");
        }
        self.rescan(&subject.item.project);
        Ok(removed)
    }

    /// Every snapshot in the projects `scope` covers, newest first, with those
    /// that record a finished worktree.
    pub(super) fn snapshots(
        &self,
        host: &SharedHost,
        scope: &Scope,
    ) -> Result<Vec<SavedSnapshot>, String> {
        use crate::process::ProcessExecutor;
        let mut snapshots = Vec::new();
        for project in self.resolve(host, scope)? {
            let (repository, name) = (project.repository, project.name);
            let command = branch::git_read_command(&repository)
                .args(restore::TRAILERS)
                .args([
                    "for-each-ref",
                    "--format=%(refname)%00%(objectname)%00%(creatordate:unix)%00%(subject)%00%(trailers:key=Cagents-Worktree,valueonly,separator=%x00)",
                    SNAPSHOT_REFS,
                    FINISHED_REFS,
                ])
                .output_limits(4 * 1024 * 1024, 64 * 1024);
            let output = crate::process::SystemProcessExecutor
                .execute(&command, &self.0.cancellation)
                .and_then(|output| output.require_success(&command.program))
                .map_err(|error| format!("{name}: {}", error.reported_detail()))?;
            snapshots.extend(parse_snapshots(&output.stdout, &repository, &name));
        }
        snapshots.sort_by(|a, b| b.created_at_unix_ms.cmp(&a.created_at_unix_ms));
        Ok(snapshots)
    }

    /// The card named `name` and what its worktree is judged against: the
    /// default branch, and a merged pull request's base and exact head.
    fn subject(&self, host: &SharedHost, scope: &Scope, name: &str) -> Result<Subject, String> {
        let board = self.board(host, scope, false)?;
        self.subject_of(Self::card(&board, name)?)
    }

    /// [`Self::subject`] for a card already found.
    pub(super) fn subject_of(&self, item: Item) -> Result<Subject, String> {
        if let crate::work::ItemKey::Branch(identity) = &item.key
            && crate::work::branch_name(identity).to_str().is_none()
        {
            return Err(INVALID_BRANCH_NAME.into());
        }
        let gone = |meant: &dyn Fn(&WorktreeRecord) -> bool| {
            restore::gone(&item.project, meant, &self.0.cancellation)
        };
        let Some(worktree) = &item.worktree else {
            let none = format!("{} has no worktree to remove", item.label());
            // The board leaves out one whose folder is gone.
            let crate::work::ItemKey::Branch(identity) = &item.key else {
                return Err(none);
            };
            let reference = format!(
                "refs/heads/{}",
                crate::work::branch_name(identity).to_string_lossy()
            );
            let told = gone(&|record| record.branch.as_deref() == Some(reference.as_str()))?;
            return Err(told.unwrap_or(none));
        };
        if worktree.primary {
            return Err("The primary worktree is never removed".into());
        }
        let path = match std::fs::canonicalize(&worktree.path) {
            Ok(path) => path,
            Err(error) => {
                let unopened = format!("Cannot open {}: {error}", worktree.path.display());
                let told = gone(&|record| record.path == worktree.path)?;
                return Err(told.unwrap_or(unopened));
            }
        };
        let branch = match &item.key {
            crate::work::ItemKey::Branch(identity) => Some(crate::work::branch_name(identity)),
            crate::work::ItemKey::Worktree(_) => item.branch.as_deref().map(Into::into),
        };
        let (request, merged_pull_request) = self.judged_against(
            &item.project,
            path,
            branch.as_deref().and_then(|branch| branch.to_str()),
            item.head.as_ref().map(|head| head.oid.as_str()),
        )?;
        Ok(Subject {
            item,
            request,
            merged_pull_request,
        })
    }

    /// What the worktree at `path` is judged against, and the merged pull
    /// request whose head is exactly `head`, whose base counts too.
    fn judged_against(
        &self,
        project: &Path,
        path: PathBuf,
        branch: Option<&str>,
        head: Option<&str>,
    ) -> Result<(worktree_content::Request, Option<u64>), String> {
        let merged = branch.and_then(|branch| {
            let snapshot = self.forge_snapshot(project).ok().flatten()?;
            snapshot
                .for_branch(branch, head)
                .filter(|pull_request| {
                    pull_request.state.0 == "MERGED"
                        && Some(pull_request.head_ref_oid.as_str()) == head
                })
                .map(|pull_request| {
                    (
                        pull_request.number,
                        snapshot.repository.clone(),
                        pull_request.base_ref_name.clone(),
                        pull_request.head_ref_oid.clone(),
                    )
                })
        });
        let (merged_pull_request, targets, merged_head) = match merged {
            Some((number, repository, base, head)) => {
                let mut targets = remote_branches(&path, &base)?;
                // It merged into one repository, so another remote's branch of
                // the same name, such as a fork's, doesn't have it by that.
                if targets.len() > 1 {
                    let remotes = landing::Remotes::of(&path, &self.0.cancellation)?;
                    if targets
                        .iter()
                        .any(|target| remotes.hold(target, &repository))
                    {
                        targets.retain(|target| remotes.hold(target, &repository));
                    }
                }
                (Some(number), targets, Some(head))
            }
            None => (None, Vec::new(), None),
        };
        Ok((
            worktree_content::Request {
                path,
                targets,
                merged_head,
            },
            merged_pull_request,
        ))
    }

    fn fetch(&self, worktree: &Path) -> Result<(), String> {
        use crate::process::ProcessExecutor;
        let command = branch::git_command(worktree)
            .args(["fetch", "--all", "--no-tags", "--quiet"])
            .timeout(FETCH_TIMEOUT)
            .output_limits(64 * 1024, 64 * 1024);
        crate::process::SystemProcessExecutor
            .execute(&command, &self.0.cancellation)
            .and_then(|output| output.require_success(&command.program))
            .map(drop)
            .map_err(|error| format!("Fetching failed: {}", error.reported_detail()))
    }
}

/// Confirms under the removal's locks that the worktree still matches
/// `token`, saving its unsaved content in `taken` as it does when `keep` asks,
/// unless this removal already has: a snapshot holds what `token` binds.
/// Commits only the worktree's own log still reaches are saved too, unless
/// they are to be discarded, since no plan names them. The `record` of a
/// finished worktree is a snapshot even if there is nothing to save.
fn confirm_content(
    request: &worktree_content::Request,
    token: &str,
    keep: Keep,
    record: bool,
    branch_stays: bool,
    taken: &mut Option<worktree_content::Snapshot>,
    cancellation: &CancellationToken,
) -> Result<(), ContentError> {
    if taken.is_none() && keep != Keep::Discard {
        let abandoned = abandoned_in(&request.path, branch_stays, cancellation)?;
        if record || keep == Keep::Snapshot || !abandoned.is_empty() {
            let snapshot = if record {
                analysis::snapshot_finished
            } else {
                analysis::snapshot
            };
            *taken = Some(snapshot(request, token, &abandoned, cancellation)?);
            return Ok(());
        }
    }
    let inspection = analysis::inspect_again(request, taken.as_ref(), cancellation)?;
    if inspection.token.as_deref() != Some(token) {
        return Err(ContentError::Changed);
    }
    Ok(())
}

/// [`analysis::abandoned`] for the worktree at `path`.
fn abandoned_in(
    path: &Path,
    branch_stays: bool,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, ContentError> {
    let git = crate::project_location::git_directories(path)
        .ok_or_else(|| ContentError::Abandoned("its Git directory can't be read".into()))?;
    analysis::abandoned(path, &git.common, &git.private, branch_stays, cancellation)
}

/// [`analysis::forget`] for the worktree at `path`, if it is still there with
/// Git's record of it.
fn forget_in(
    path: &Path,
    snapshot: &worktree_content::Snapshot,
    cancellation: &CancellationToken,
) -> bool {
    crate::project_location::git_directories(path).is_some_and(|git| {
        crate::workspace_model::registered_linked_worktree(&git.common, path)
            .is_some_and(|admin| admin == git.private)
            && analysis::forget(path, &git.private, snapshot, cancellation)
    })
}

fn compact_removed_view(host: &SharedHost, repository: &Path, path: &Path) -> Result<(), String> {
    // Rechecking Git registration must leave the execution connection free.
    let connection = agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .execution_connection()?;
    if let Some((sequence, effects)) = connection.compact_worktree_view(repository, path)? {
        super::super::announce_compacted_views(host, sequence, &effects);
    }
    Ok(())
}

impl Subject {
    fn plan(&self, inspection: Inspection) -> RemovalPlan {
        RemovalPlan {
            item: self.item.label(),
            project: self.item.project.clone(),
            project_name: self.item.project_name.clone(),
            inspection,
            merged_pull_request: self.merged_pull_request,
        }
    }
}

/// Every remote's copy of `branch`, as full ref names. A pull request's base
/// lives on whichever remote it was opened against.
fn remote_branches(worktree: &Path, branch: &str) -> Result<Vec<String>, String> {
    use crate::process::ProcessExecutor;
    let command = branch::git_read_command(worktree)
        .args(["for-each-ref", "--format=%(refname)"])
        .arg(format!("refs/remotes/*/{branch}"))
        .output_limits(64 * 1024, 64 * 1024);
    let output = crate::process::SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .and_then(|output| output.require_success(&command.program))
        .map_err(|error| error.reported_detail())?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect())
}

/// `for-each-ref` records: refname, object, creation time, subject and the
/// worktree trailer, NUL-separated, one per line.
fn parse_snapshots(output: &[u8], repository: &Path, name: &str) -> Vec<SavedSnapshot> {
    String::from_utf8_lossy(output)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let refname = fields.next()?.to_owned();
            let oid = fields.next()?.to_owned();
            let created_at_unix_ms = fields
                .next()?
                .parse::<u64>()
                .ok()
                .map(|seconds| seconds * 1000);
            let subject = fields.next()?.to_owned();
            let worktree = fields
                .next()
                .filter(|path| path.starts_with('/'))
                .map(PathBuf::from);
            Some(SavedSnapshot {
                project: repository.to_owned(),
                project_name: name.to_owned(),
                refname,
                oid,
                created_at_unix_ms,
                subject,
                worktree,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
