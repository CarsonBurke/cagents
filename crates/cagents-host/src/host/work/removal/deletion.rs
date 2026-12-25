//! Deleting one worktree as a person asked in a window: review what it would
//! lose, then delete it while it is still what they confirmed. Unlike a card's
//! removal it closes the worktree's own sessions, always saves what a snapshot
//! can keep, and needs no card.
use std::{
    cell::Cell,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use super::{
    CancellationToken, ContentError, DISCARDING, UNREAD, abandoned_in, analysis, branch,
    discards::Discards, forget_in, judgement, restore,
};
use crate::{
    host::{
        client::{close_worktree_sessions, worktree_sessions},
        state::{ClientId, SharedHost},
        worktree_removal::{Reservation, ensure_left},
    },
    repository::{
        CREATION_LOCK, ON_ANOTHER_DEVICE, RepositoryService, WorktreeRecord, may_be_disconnected,
        refuse_nested_worktrees, will_go_too,
    },
    worktree_cleanup::{
        FencedTarget, MissingRecord, WORKTREE_CHANGED, WRITTEN_MEANWHILE, recover_now,
        remove_confirmed, running_windows, survey, underway,
    },
    worktree_content::{self, Verdict},
    worktree_deletion::{Confirmed, Content, Deleted, Reply, Review, Session},
    worktree_snapshot::save_abandoned,
};

const CONTENT_CHANGED: &str =
    "What's in the worktree changed after you confirmed. Nothing was deleted.";
/// The same while sessions are open, one of which may be what changes it.
const CONTENT_CHANGING: &str = "What's in the worktree changed after you confirmed. Nothing was \
     deleted. If something in one of its terminals is still writing there, stop it first.";
const CLOSED_THEN_CHANGED: &str = "Its sessions changed the worktree before they closed. Nothing \
     was deleted. Check what would be lost now.";
const NEW_SESSION: &str =
    "Another session opened in the worktree after you confirmed. Nothing was deleted.";
const NOW_WORKING: &str =
    "An agent started working in the worktree after you confirmed. Nothing was deleted.";
const HALF_REMOVED: &str = "Git no longer tracks this folder, so cagents can't tell what would \
     be lost. Move anything you need out of it and delete the folder, then delete the worktree \
     again.";

/// Why a worktree stays whose abandoned commits can't be kept, or whose discards
/// can't be read, and the way out.
fn unkept(error: impl std::fmt::Display) -> String {
    format!("{error}. In a terminal, `cagents work rm --discard` {DISCARDING}")
}

/// The same for one whose folder is gone.
fn unkept_missing(
    repository: &Path,
    path: &Path,
    common: &Path,
    admin: &Path,
    error: &ContentError,
    cancellation: &CancellationToken,
) -> String {
    let ways_out = ways_out(repository, path, common, admin, "them", "", cancellation);
    format!("{error}. {ways_out}")
}

/// How to keep or discard `what` only Git's record of the missing worktree at
/// `path` holds. `common` is the repository's Git directory, `admin` the
/// worktree's. `beside` is said before how to discard it.
fn ways_out(
    repository: &Path,
    path: &Path,
    common: &Path,
    admin: &Path,
    what: &str,
    beside: &str,
    cancellation: &CancellationToken,
) -> String {
    // Made again where a disk is mounted, it would hide the one on the disk.
    let first = if may_be_disconnected(path, common, admin) {
        "It may be on a disk that isn't connected. If so, it is still there: connect the disk. "
    } else {
        ""
    };
    let bring_back = service()
        .bring_back_advice(admin, path, cancellation)
        // Discarding must not be left to look like the way to keep it.
        .unwrap_or_else(|error| {
            format!(
                "How to bring that worktree back couldn't be worked out: {error}\n\n\
                 Try again before you discard anything. If its folder was moved, run this in \
                 the folder:\n\
                 git worktree repair"
            )
        });
    let remove = restore::remove_command(repository, path);
    format!(
        "{first}{ON_ANOTHER_DEVICE}\n\n{bring_back}{beside}\n\n\
         To discard {what} and anything else only that record holds, run {remove}."
    )
}

/// A linked worktree as Git lists it now.
struct Located {
    record: WorktreeRecord,
    /// Its canonical directory; `None` when the folder is gone.
    folder: Option<PathBuf>,
}

fn service() -> RepositoryService<crate::process::SystemProcessExecutor> {
    RepositoryService::system("git")
}

fn locate(
    repository: &Path,
    path: &Path,
    cancellation: &CancellationToken,
) -> Result<Located, String> {
    if !repository.is_absolute() || !path.is_absolute() {
        return Err("The worktree path must be absolute".into());
    }
    let list = || {
        service()
            .list_worktrees(repository, cancellation)
            .map_err(|error| error.to_string())
    };
    let mut records = list()?;
    // As for a restore, asking again tries again, which may end the lock.
    if records
        .iter()
        .find(|record| record.path == path)
        .and_then(|record| record.lock.reason.as_deref())
        .is_some_and(|reason| underway(repository, path, reason).is_some())
    {
        recover_now(repository);
        records = list()?;
    }
    let index = records
        .iter()
        .position(|record| record.path == path)
        .ok_or("Git no longer lists this worktree.")?;
    let record = &records[index];
    if index == 0 || record.bare {
        return Err("The primary worktree can't be deleted.".into());
    }
    let folder = match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("Cannot open {}: {error}", path.display())),
        // A file or link now at the registered path is something else.
        Ok(metadata) if !metadata.is_dir() => return Err(WORKTREE_CHANGED.into()),
        Ok(_) => {
            if matches!(
                path.join(".git").symlink_metadata(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            ) {
                return Err(HALF_REMOVED.into());
            }
            Some(path.canonicalize().map_err(|error| error.to_string())?)
        }
    };
    let reason = record.lock.reason.as_deref();
    // The window that asks may own the creation whose lock this is, and clear
    // it, so the inspection reports it.
    let creating =
        folder.is_some() && reason.is_some_and(|reason| reason.starts_with(CREATION_LOCK));
    if record.lock.locked && !creating {
        // One that can still be put back couldn't be once it is unlocked.
        return Err(restore::locked(
            repository,
            path,
            reason,
            folder.is_some(),
            cancellation,
        )?);
    }
    if folder.is_none() {
        refuse_nested_worktrees(path, &records)?;
    }
    Ok(Located {
        record: record.clone(),
        folder,
    })
}

/// Binds the record of a worktree whose folder is gone.
fn missing_token(record: &WorktreeRecord) -> String {
    analysis::token(&[
        b"missing",
        record.path.as_os_str().as_bytes(),
        record.head_oid.as_deref().unwrap_or("").as_bytes(),
        record.branch.as_deref().unwrap_or("").as_bytes(),
    ])
}

fn short_branch(record: &WorktreeRecord) -> Option<&str> {
    let branch = record.branch.as_deref()?;
    Some(branch.strip_prefix("refs/heads/").unwrap_or(branch))
}

/// What the worktree's content is judged against, and the merged pull request
/// that contributes to it.
fn judged_against(
    host: &SharedHost,
    repository: &Path,
    path: &Path,
    record: &WorktreeRecord,
) -> Result<(worktree_content::Request, Option<u64>), String> {
    match host.services().work() {
        Some(work) => work.judged_against(
            repository,
            path.to_owned(),
            short_branch(record),
            record.head_oid.as_deref(),
        ),
        None => Ok((
            worktree_content::Request {
                path: path.to_owned(),
                targets: Vec::new(),
                merged_head: None,
            },
            None,
        )),
    }
}

/// Refuses to retire the record of a missing worktree while the record holds
/// work of its own. Returns the record as it was before that was looked at.
fn refuse_losing_record(
    repository: &Path,
    path: &Path,
    cancellation: &CancellationToken,
) -> Result<MissingRecord, String> {
    use crate::process::ProcessExecutor;
    let command = branch::git_read_command(repository)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output_limits(64 * 1024, 64 * 1024);
    let output = crate::process::SystemProcessExecutor
        .execute(&command, cancellation)
        .and_then(|output| output.require_success(&command.program))
        .map_err(|error| error.reported_detail())?;
    let common = Path::new(std::ffi::OsStr::from_bytes(output.stdout.trim_ascii_end()));
    let found = MissingRecord::find(common, path)
        .ok_or("Git's record of this worktree could not be read. Nothing was deleted.")?;
    let admin = found.admin();
    match service()
        .recorded_work(admin, cancellation)
        .map_err(|error| error.to_string())?
    {
        None => Ok(found),
        Some(work) => {
            let keep = work
                .keeping_command(admin)
                .map(|command| {
                    format!(
                        "To move them to the stash, run `{command}` in the project, then try \
                         again. "
                    )
                })
                .or_else(|| work.copying_advice().map(|advice| format!("{advice} ")))
                .unwrap_or_default();
            let ways_out = ways_out(
                repository,
                path,
                common,
                admin,
                &work.to_string(),
                &will_go_too(repository, common, admin, &work, cancellation),
                cancellation,
            );
            Err(format!(
                "This worktree's folder is gone, but Git still keeps {work} for it. \
                 {keep}{ways_out}"
            ))
        }
    }
}

/// How many of the worktree's commits no remote has, when there is a remote.
fn unpushed(repository: &Path, head: &str, cancellation: &CancellationToken) -> Option<u32> {
    use crate::process::ProcessExecutor;
    let read = |arguments: &[&str]| {
        let command = branch::git_read_command(repository)
            .args(arguments)
            .output_limits(64 * 1024, 64 * 1024);
        crate::process::SystemProcessExecutor
            .execute(&command, cancellation)
            .and_then(|output| output.require_success(&command.program))
            .inspect_err(|error| tracing::warn!(%error, "could not count unpushed commits"))
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
    };
    if read(&["remote"])?.trim().is_empty() {
        return None;
    }
    read(&["rev-list", "--count", head, "--not", "--remotes"])?
        .trim()
        .parse()
        .ok()
}

pub(in crate::host) fn review(
    host: &SharedHost,
    client_id: ClientId,
    repository: &Path,
    path: &Path,
) -> Result<Review, String> {
    let cancellation = &CancellationToken::new();
    let Located { record, folder } = locate(repository, path, cancellation)?;
    let (content, merged_pull_request) = match &folder {
        Some(folder) => {
            let (request, merged) = judged_against(host, repository, folder, &record)?;
            let mut inspection =
                analysis::inspect(&request, cancellation).map_err(|error| error.to_string())?;
            let mut lost = None;
            if let Some(token) = &mut inspection.token {
                // Better said now than once its sessions are closed.
                abandoned_in(folder, true, cancellation).map_err(unkept)?;
                let discards = Discards::in_worktree(folder).map_err(unkept)?;
                *token = discards.bind(token);
                lost = discards.lost();
            }
            let content = match lost {
                Some(lost) => Content::WithDiscards {
                    inspection,
                    discarded: format!("It {lost}."),
                },
                None => Content::Inspected(inspection),
            };
            (content, merged)
        }
        None => {
            service().refuse_losing_detached_commits(repository, &record, cancellation)?;
            let found = refuse_losing_record(repository, path, cancellation)?;
            let (common, admin) = (found.common(), found.admin());
            analysis::abandoned(repository, common, admin, true, cancellation).map_err(
                |error| unkept_missing(repository, path, common, admin, &error, cancellation),
            )?;
            let branch = short_branch(&record).map(str::to_owned);
            let token = missing_token(&record);
            let content = if may_be_disconnected(path, common, admin) {
                Content::Disconnected { branch, token }
            } else {
                Content::Missing { branch, token }
            };
            (content, None)
        }
    };
    let judgement = match &content {
        Content::Inspected(inspection) | Content::WithDiscards { inspection, .. } => {
            let pull_requests = host
                .services()
                .work()
                .map_or(Err(UNREAD), |work| work.forge_snapshot(repository));
            Some(judgement::judge(&pull_requests, inspection, cancellation))
        }
        Content::Missing { .. } | Content::Disconnected { .. } => None,
    };
    let unpushed = record
        .head_oid
        .as_deref()
        .and_then(|head| unpushed(repository, head, cancellation));
    Ok(Review {
        content,
        merged_pull_request,
        unpushed,
        // Last, so it is as fresh as the review can be.
        sessions: worktree_sessions(host, client_id, folder.as_deref().unwrap_or(path))?,
        judgement,
    })
}

/// Why the sessions there now are not the ones the person agreed to close.
fn unconfirmed(now: &[Session], confirmed: &[Session]) -> Option<&'static str> {
    now.iter().find_map(
        |session| match confirmed.iter().find(|other| other.id == session.id) {
            None => Some(NEW_SESSION),
            Some(confirmed) if session.working && !confirmed.working => Some(NOW_WORKING),
            Some(_) => None,
        },
    )
}

/// Says so after a refusal if some of the sessions `before` it are gone.
fn some_closed(
    host: &SharedHost,
    client_id: ClientId,
    path: &Path,
    before: &[Session],
) -> impl Fn(&str) -> String {
    let some = worktree_sessions(host, client_id, path).is_ok_and(|now| {
        before
            .iter()
            .any(|session| now.iter().all(|other| other.id != session.id))
    });
    move |refusal| {
        if some {
            format!(
                "{}. Some of the sessions there were closed.",
                refusal.trim_end_matches('.')
            )
        } else {
            refusal.to_owned()
        }
    }
}

const UNCONFIRMED_LOSS: &str = "It holds files that can't be saved first; confirm losing them";

/// Whether it would lose what no snapshot keeps though nobody agreed to that.
fn loses_unconfirmed(inspection: &worktree_content::Inspection, confirmed: &Confirmed) -> bool {
    !confirmed.discard
        && matches!(
            inspection.verdict,
            Verdict::Unsaved {
                beyond_snapshot: true,
                ..
            }
        )
}

fn changed(reason: &str) -> Reply {
    Reply::Changed {
        reason: reason.into(),
    }
}

pub(in crate::host) fn delete(
    host: &SharedHost,
    client_id: ClientId,
    confirmed: &Confirmed,
) -> Result<Reply, String> {
    let cancellation = &CancellationToken::new();
    let repository = confirmed.repository.as_path();
    let Located { record, folder } = locate(repository, &confirmed.path, cancellation)?;
    let Some(folder) = folder else {
        return delete_missing(host, client_id, confirmed, &record, cancellation);
    };
    // From here no session starts inside the worktree.
    let reservation = Reservation::install(host, &folder).map_err(|error| error.message)?;
    let target = FencedTarget::capture(
        repository,
        &folder,
        short_branch(&record).map(str::to_owned),
    )?;
    if !reservation.protects(target.checkout()) {
        return Ok(changed(WORKTREE_CHANGED));
    }
    let (request, _) = judged_against(host, repository, &folder, &record)?;
    let sessions = worktree_sessions(host, client_id, &folder)?;
    if let Some(reason) = unconfirmed(&sessions, &confirmed.sessions) {
        return Ok(changed(reason));
    }
    let mut windows = running_windows()?;
    if !sessions.is_empty() {
        // Refuse what can be refused while everything still runs. An agent in
        // the middle of a turn may change files until it closes, which the
        // person agreed to, so only the content it leaves is judged.
        let inspection =
            analysis::inspect(&request, cancellation).map_err(|error| error.to_string())?;
        if let Verdict::Blocked(_) = inspection.verdict {
            return Ok(changed(CONTENT_CHANGED));
        }
        let working = sessions.iter().any(|session| session.working);
        let discards = Discards::in_worktree(&folder).map_err(unkept)?;
        let same = inspection
            .token
            .as_deref()
            .is_some_and(|token| discards.bind(token) == confirmed.token);
        if !working && !same {
            return Ok(changed(CONTENT_CHANGING));
        }
        if loses_unconfirmed(&inspection, confirmed) {
            return if same {
                Err(UNCONFIRMED_LOSS.into())
            } else {
                Ok(changed(CONTENT_CHANGED))
            };
        }
        // The review looked before it was known whether the branch goes too.
        abandoned_in(&folder, !confirmed.delete_branch, cancellation).map_err(unkept)?;
        reservation.ensure_no_visitors(host)?;
        reservation.ensure_unclaimed(host)?;
        reservation.ensure_no_outside_processes(&windows)?;
        // Those checks take a while, and closing several sessions longer; an
        // agent can start a turn at any point until its own session closes.
        let changed_since = Cell::new(None);
        let closed = close_worktree_sessions(host, client_id, &folder, || {
            if !target.checkout().is_current() {
                return Err(WORKTREE_CHANGED.into());
            }
            let now = worktree_sessions(host, client_id, &folder)?;
            match unconfirmed(&now, &confirmed.sessions) {
                Some(reason) => {
                    changed_since.set(Some(reason));
                    Err(reason.into())
                }
                None => Ok(()),
            }
        });
        if let Err(error) = closed {
            let closed = some_closed(host, client_id, &folder, &sessions);
            return match changed_since.get() {
                Some(reason) => Ok(changed(&closed(reason))),
                None => Err(closed(&error.message)),
            };
        }
    }
    // What fails from here on fails with the sessions gone.
    let after_closing = |error: String| {
        if sessions.is_empty() {
            error
        } else {
            format!(
                "{}. The sessions there were closed.",
                error.trim_end_matches('.')
            )
        }
    };
    if !sessions.is_empty() {
        reservation.await_automations(host).map_err(after_closing)?;
        // One may have opened since, and the list from before still names the
        // rest.
        if let Ok(now) = running_windows() {
            windows = now;
        }
    }
    reservation.ensure_unoccupied(host).map_err(after_closing)?;

    let mut snapshot = None;
    let mut keeps_work = false;
    let mut content_changed = false;
    let mut head = None;
    let mut landed = false;
    let mut checked = Err(CONTENT_CHANGING.into());
    let removed = remove_confirmed(
        target,
        || {
            reservation.read_undisturbed_beside(&windows, || {
                checked = Ok(survey(&folder)?);
                // One already taken holds these too.
                let abandoned = match snapshot {
                    Some(_) => Vec::new(),
                    None => abandoned_in(&folder, !confirmed.delete_branch, cancellation)
                        .map_err(unkept)?,
                };
                // They need a snapshot whatever else is there, so reading the
                // worktree once is enough.
                let (inspection, content) = if abandoned.is_empty() {
                    analysis::inspect_again(&request, snapshot.as_ref(), cancellation)
                        .map(|inspection| (inspection, None))
                } else {
                    analysis::inspect_to_store(&request, cancellation)
                }
                .map_err(|error| error.to_string())?;
                let discards = Discards::in_worktree(&folder).map_err(unkept)?;
                let Some(token) = inspection
                    .token
                    .as_deref()
                    .filter(|token| discards.bind(token) == confirmed.token)
                else {
                    content_changed = true;
                    return Err(CONTENT_CHANGED.into());
                };
                if loses_unconfirmed(&inspection, confirmed) {
                    return Err(UNCONFIRMED_LOSS.into());
                }
                keeps_work = inspection.snapshot_keeps_work();
                // One already taken holds this same content.
                let saved = match content {
                    Some(content) => {
                        Some(content.store(inspection.branch.as_deref(), &abandoned, false))
                    }
                    None => (snapshot.is_none() && keeps_work)
                        .then(|| analysis::snapshot(&request, token, &[], cancellation)),
                };
                if let Some(saved) = saved {
                    snapshot = Some(saved.map_err(|error| {
                        content_changed = matches!(error, ContentError::Changed);
                        format!("What it holds couldn't be saved first: {error}")
                    })?);
                }
                landed = inspection.verdict == Verdict::Landed;
                head = inspection.head;
                Ok(())
            })?;
            checked
        },
        |aside| ensure_left(aside, &windows),
    );
    if removed.is_err() && !keeps_work {
        snapshot = snapshot.filter(|snapshot| !forget_in(&folder, snapshot, cancellation));
    }
    let worktree = match removed {
        Ok(worktree) => worktree,
        Err(error) if content_changed || error == WRITTEN_MEANWHILE => {
            let reason = if sessions.is_empty() {
                CONTENT_CHANGED
            } else {
                CLOSED_THEN_CHANGED
            };
            return Ok(changed(&match &snapshot {
                Some(snapshot) => format!(
                    "{reason} What it held before is saved in {}.",
                    snapshot.refname
                ),
                None => reason.into(),
            }));
        }
        Err(error) => {
            // Git may have got part of the way.
            settle(host, repository, &folder);
            let mut error = after_closing(error);
            if confirmed.delete_branch {
                error = format!("{}. The branch is kept.", error.trim_end_matches('.'));
            }
            return Err(match &snapshot {
                Some(snapshot) => format!(
                    "{}. What it held is also saved in {}",
                    error.trim_end_matches('.'),
                    snapshot.refname
                ),
                None => error,
            });
        }
    };
    drop(reservation);
    let mut deleted = Deleted {
        worktree: Some(worktree),
        snapshot,
        deleted_branch: None,
        branch_error: None,
    };
    if confirmed.delete_branch
        && let Some(branch) = short_branch(&record)
    {
        let result = if landed {
            branch::delete_landed(repository, branch, head.as_deref(), cancellation)
        } else {
            Err("its commits haven't landed".into())
        };
        match result {
            Ok(()) => deleted.deleted_branch = Some(branch.to_owned()),
            Err(error) => deleted.branch_error = Some(error),
        }
    }
    settle(host, repository, &folder);
    Ok(Reply::Deleted(Box::new(deleted)))
}

/// Retires Git's record of a worktree whose folder is gone.
fn delete_missing(
    host: &SharedHost,
    client_id: ClientId,
    confirmed: &Confirmed,
    record: &WorktreeRecord,
    cancellation: &CancellationToken,
) -> Result<Reply, String> {
    let (repository, path) = (confirmed.repository.as_path(), confirmed.path.as_path());
    if missing_token(record) != confirmed.token {
        return Ok(changed(CONTENT_CHANGED));
    }
    service().refuse_losing_detached_commits(repository, record, cancellation)?;
    refuse_losing_record(repository, path, cancellation)?;
    let sessions = worktree_sessions(host, client_id, path)?;
    if let Some(reason) = unconfirmed(&sessions, &confirmed.sessions) {
        return Ok(changed(reason));
    }
    let still_missing = || matches!(path.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    let changed_since = Cell::new(None);
    let closed = close_worktree_sessions(host, client_id, path, || {
        let now = worktree_sessions(host, client_id, path)?;
        let reason = if still_missing() {
            unconfirmed(&now, &confirmed.sessions)
        } else {
            Some(WORKTREE_CHANGED)
        };
        changed_since.set(reason);
        reason.map_or(Ok(()), |reason| Err(reason.into()))
    });
    if let Err(error) = closed {
        let closed = some_closed(host, client_id, path, &sessions);
        return match changed_since.get() {
            Some(reason) => Ok(changed(&closed(reason))),
            None => Err(closed(&error.message)),
        };
    }
    // The sessions had until now to stage something in Git's record.
    let found = refuse_losing_record(repository, path, cancellation)?;
    let (common, admin) = (found.common(), found.admin());
    if !still_missing() {
        return Ok(changed(WORKTREE_CHANGED));
    }
    let snapshot = keep_abandoned(repository, common, admin, record, cancellation)
        .map_err(|error| unkept_missing(repository, path, common, admin, &error, cancellation))?;
    if let Err(error) = found.forget() {
        let snapshot = snapshot
            .filter(|snapshot| !analysis::forget(repository, admin, snapshot, cancellation));
        return match snapshot {
            Some(snapshot) => Err(format!(
                "{}. Commits it had moved away from are also saved in {}",
                error.trim_end_matches('.'),
                snapshot.refname
            )),
            // Otherwise the error says where Git's record is now.
            None if !still_missing() && found.is_there() => Ok(changed(WORKTREE_CHANGED)),
            None => Err(error),
        };
    }
    settle(host, repository, path);
    Ok(Reply::Deleted(Box::new(Deleted {
        worktree: None,
        snapshot,
        deleted_branch: None,
        branch_error: confirmed
            .delete_branch
            .then(|| "its folder was gone, so its commits weren't checked".into()),
    })))
}

/// Saves the commits that only the log of a missing worktree still reaches, if
/// there are any. Its branch always stays.
fn keep_abandoned(
    repository: &Path,
    common: &Path,
    admin: &Path,
    record: &WorktreeRecord,
    cancellation: &CancellationToken,
) -> Result<Option<worktree_content::Snapshot>, ContentError> {
    let abandoned = analysis::abandoned(repository, common, admin, true, cancellation)?;
    save_abandoned(repository, record, &abandoned, cancellation)
}

/// Tells the rest of the daemon that the worktree is gone.
fn settle(host: &SharedHost, repository: &Path, path: &Path) {
    if let Err(error) = super::compact_removed_view(host, repository, path) {
        tracing::warn!(%error, path = %path.display(), "the deleted worktree's view was not compacted");
    }
    if let Some(work) = host.services().work() {
        work.rescan(repository);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::TerminalId, worktree_deletion::SessionKind};

    /// Consent to close idle sessions covers neither a new one nor a turn
    /// that has started since; one that finished its turn is covered.
    #[test]
    fn only_the_sessions_as_confirmed_may_close() {
        let session = |working| Session {
            id: TerminalId::from_uuid(uuid::Uuid::from_u128(1)),
            kind: SessionKind::Chat,
            working,
        };
        assert_eq!(unconfirmed(&[session(false)], &[]), Some(NEW_SESSION));
        assert_eq!(
            unconfirmed(&[session(true)], &[session(false)]),
            Some(NOW_WORKING)
        );
        assert_eq!(unconfirmed(&[session(false)], &[session(true)]), None);
        assert_eq!(unconfirmed(&[], &[session(true)]), None);
    }
}
