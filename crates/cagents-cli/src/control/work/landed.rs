//! `cagents work rm --landed`: clears every worktree of a project whose work
//! landed. The daemon judges each on its own plan and says which may go
//! unreviewed, and each is removed as one card's removal is.
use super::*;
use cagents::work::{ClearingPlan, PlanClearing};

/// How often a long check says how far it is.
const PROGRESS: usize = 25;

/// A landed worktree that stays, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct Kept {
    item: String,
    path: PathBuf,
    reason: String,
}

/// The landed worktrees of a project, by whether clearing them loses nothing.
#[derive(Debug, Default)]
struct Sorted {
    clear: Vec<RemovalPlan>,
    kept: Vec<Kept>,
}

/// What a run removed, and what it was asked to remove but didn't.
#[derive(Debug, Default)]
struct Cleared {
    removed: Vec<Removed>,
    failed: Vec<Kept>,
    /// Left once a failure showed that these would fail alike.
    untried: Vec<Kept>,
}

/// A plan the daemon didn't give.
enum Unplanned {
    /// It answered that it can't, or not in time: this worktree stays.
    Stays(String),
    /// No other would get an answer either.
    Failed(AppError),
}

/// A removal that didn't happen, or may not have.
struct Unremoved {
    error: AppError,
    /// The next would fail alike, or the daemon may still be at this one.
    ends: bool,
}

/// How a completed removal was invoked, so its follow-up commands name the
/// same program and project.
#[derive(Clone, Copy)]
struct Ran<'a> {
    program: &'a str,
    project: Option<&'a str>,
}

/// Why a worktree whose pull request merged was not placed in `Landed`
/// and stays instead of being cleared.
fn merged_stay_reason(item: &Item, shell: Option<&Path>, path: &Path) -> String {
    let mut reasons = Vec::new();
    if item
        .pull_request
        .as_ref()
        .is_some_and(|pull_request| !pull_request.contains_local_head)
    {
        reasons.push("it has commits beyond its merged pull request".to_owned());
    }
    match &item.dirty {
        Some(dirty) if dirty.paths > 0 => {
            reasons.push("it has uncommitted changes".to_owned());
        }
        None => {
            reasons.push(match &item.error {
                Some(error) => format!(
                    "its changes could not be read: {}",
                    super::super::format::home_shortened(error)
                ),
                None => "its changes could not be read".to_owned(),
            });
        }
        Some(_) => {}
    }
    if !item.sessions.is_empty() {
        reasons.push("a terminal or chat is open there".to_owned());
    } else if shell.is_some_and(|directory| directory.starts_with(path)) {
        reasons.push("this shell is inside it".to_owned());
    }
    if reasons.is_empty() {
        return format!("its card is in {}", item.column.label());
    }
    reasons.join("; ")
}

/// The landed worktrees among `items` that the daemon is asked about, the
/// rest of the landed ones with why they stay. `shell` is this command's own
/// working directory, which would refuse the removal of a worktree it is in.
fn candidates(items: Vec<Item>, shell: Option<&Path>) -> (Vec<(Item, String)>, Vec<Kept>) {
    let mut ask = Vec::new();
    let mut kept = Vec::new();
    for item in items {
        let Some(worktree) = &item.worktree else {
            continue;
        };
        if worktree.primary {
            continue;
        }
        let path = &worktree.path;
        if item.column != Column::Landed {
            let merged = !item.pinned
                && item
                    .pull_request
                    .as_ref()
                    .is_some_and(|pull_request| pull_request.state == PullRequestState::Merged);
            if merged {
                kept.push(Kept {
                    item: item.label(),
                    path: path.clone(),
                    reason: merged_stay_reason(&item, shell, path),
                });
            }
            continue;
        }
        let reason = if !item.sessions.is_empty() {
            "a terminal or chat is open there"
        } else if shell.is_some_and(|directory| directory.starts_with(path)) {
            "this shell is inside it"
        } else if let Some(name) = path.to_str() {
            let name = name.to_owned();
            ask.push((item, name));
            continue;
        } else {
            "its path isn't valid UTF-8; remove it with Git"
        };
        kept.push(Kept {
            item: item.label(),
            path: path.clone(),
            reason: reason.to_owned(),
        });
    }
    (ask, kept)
}

/// Sorts the landed `items` by what the daemon's `plan` says of each.
fn sort(
    items: Vec<Item>,
    shell: Option<&Path>,
    mut plan: impl FnMut(usize, usize, String) -> Result<ClearingPlan, Unplanned>,
) -> Result<Sorted, AppError> {
    let (ask, kept) = candidates(items, shell);
    let mut sorted = Sorted {
        clear: Vec::new(),
        kept,
    };
    let total = ask.len();
    for (position, (item, name)) in ask.into_iter().enumerate() {
        let path = PathBuf::from(&name);
        let reason = match plan(position, total, name) {
            Ok(ClearingPlan { plan, stays: None }) => {
                sorted.clear.push(plan);
                continue;
            }
            Ok(ClearingPlan {
                stays: Some(reason),
                ..
            })
            | Err(Unplanned::Stays(reason)) => reason,
            Err(Unplanned::Failed(error)) => return Err(error),
        };
        sorted.kept.push(Kept {
            item: item.label(),
            path,
            reason,
        });
    }
    Ok(sorted)
}

/// Removes each planned worktree. One that is refused doesn't stop the
/// others unless they would be refused alike.
fn clear(
    plans: &[RemovalPlan],
    mut remove: impl FnMut(usize, &RemovalPlan) -> Result<Removed, Unremoved>,
) -> Cleared {
    let kept = |plan: &RemovalPlan, reason: String| Kept {
        item: plan.item.clone(),
        path: plan.inspection.path.clone(),
        reason,
    };
    let mut cleared = Cleared::default();
    for (position, plan) in plans.iter().enumerate() {
        match remove(position, plan) {
            Ok(removed) => cleared.removed.push(removed),
            Err(Unremoved { error, ends }) => {
                cleared.failed.push(kept(plan, error.message));
                if ends {
                    cleared.untried = plans[position + 1..]
                        .iter()
                        .map(|plan| kept(plan, "not tried".to_owned()))
                        .collect();
                    break;
                }
            }
        }
    }
    cleared
}

/// Fetches the project's remotes first when `fetch` is asked, then reads the
/// Work board (asking for a fresh scan and forge poll after fetching).
fn prepare_board<D>(
    daemon: &mut D,
    fetch: bool,
    fetch_remotes: impl FnOnce(&mut D) -> Result<(), AppError>,
    read_board: impl FnOnce(&mut D, bool) -> Result<Board, AppError>,
) -> Result<Board, AppError> {
    if fetch {
        fetch_remotes(daemon)?;
    }
    read_board(daemon, fetch)
}

pub(super) fn remove(
    arguments: RemoveArgs,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut daemon = Daemon::connect_to_remove(&arguments, context)?;
    let named = arguments
        .project
        .as_ref()
        .map(|project| project.display().to_string());
    let scope = match daemon.scope(arguments.project)? {
        Scope::All => {
            return Err(AppError::new(
                "work_removal_refused",
                "Name the project to clear with --project, or run this in one of its folders",
            ));
        }
        scope => scope,
    };
    // Progress is for a person waiting; with --json, only errors are said.
    let progress = super::super::human_output();
    let board = prepare_board(
        &mut daemon,
        arguments.fetch,
        |daemon| daemon.fetch_work(&scope, progress),
        |daemon, fresh| {
            let request = Request::Board {
                scope: scope.clone(),
                fresh,
            };
            let timeout = if fresh {
                FRESH_BOARD_TIMEOUT
            } else {
                BOARD_TIMEOUT
            };
            let Response::Board(board) = daemon.send(request, timeout)? else {
                return Err(AppError::new("work", "Unexpected Work board response"));
            };
            Ok(board)
        },
    )?;
    let sorted = sort(
        board.items,
        local_directory().as_deref(),
        |position, total, item| {
            if progress && position == 0 {
                eprintln!("Checking {}", worktrees(total));
            } else if progress && position.is_multiple_of(PROGRESS) {
                eprintln!("Checked {position} of {total}");
            }
            daemon.plan_clearing(&scope, item, context)
        },
    )?;
    // Each removal asks on a connection of its own.
    drop(daemon);
    let program = super::super::format::program();
    if arguments.dry_run || sorted.clear.is_empty() {
        return Ok(output(&sorted, &Cleared::default(), None, false));
    }
    if !arguments.yes {
        return Err(AppError::new(
            "work_removal_unconfirmed",
            format!(
                "{}\n\nPass --yes to remove them, or --dry-run to only see this plan",
                sorted_human(&sorted)
            ),
        ));
    }
    if progress {
        eprintln!("{}\n", sorted_human(&sorted));
    }
    let total = sorted.clear.len();
    let cleared = clear(&sorted.clear, |position, plan| {
        if progress {
            eprintln!(
                "Removing {} of {total}: {}",
                position + 1,
                super::super::format::plain(&plan.item)
            );
        }
        remove_planned(
            plan,
            scope.clone(),
            named.as_deref(),
            arguments.delete_branch,
            context,
        )
    });
    let output = output(
        &sorted,
        &cleared,
        Some(Ran {
            program: &program,
            project: named.as_deref(),
        }),
        progress,
    );
    if cleared.failed.is_empty() {
        return Ok(output);
    }
    Err(AppError {
        details: Some(output.data),
        ..AppError::new("work_removal_incomplete", output.human)
    })
}

impl Daemon {
    fn fetch_work(&mut self, scope: &Scope, progress: bool) -> Result<(), AppError> {
        if !self
            .client
            .supports(cagents::terminal_ipc::capabilities::Capability::WorkFetch)
        {
            return Err(AppError::new(
                "unsupported",
                older_service("The running background service is older than this command."),
            ));
        }
        if progress {
            eprintln!("Fetching remotes...");
        }
        match self.client.work_fetch(scope.clone(), PLAN_TIMEOUT) {
            Ok(Some(())) => Ok(()),
            Ok(None) => Err(AppError::new(
                "unsupported",
                older_service("The running background service is older than this command."),
            )),
            Err(error) => Err(protocol_error(error)),
        }
    }

    fn plan_clearing(
        &mut self,
        scope: &Scope,
        item: String,
        context: &ServiceRequestContext,
    ) -> Result<ClearingPlan, Unplanned> {
        let request = PlanClearing {
            scope: scope.clone(),
            item,
        };
        match self.client.plan_worktree_clearing(request, PLAN_TIMEOUT) {
            Ok(Some(plan)) => Ok(plan),
            Ok(None) => Err(Unplanned::Failed(AppError::new(
                "unsupported",
                older_service("The running background service is older than this command."),
            ))),
            Err(ControlError::Remote { code, message, .. }) if of_one_worktree(code) => {
                Err(Unplanned::Stays(message))
            }
            Err(ControlError::ReplyTimeout { .. }) => {
                // The late answer would be read as the next one's.
                *self = Self::connect(context, false).map_err(Unplanned::Failed)?;
                Err(Unplanned::Stays("it couldn't be checked in time".into()))
            }
            Err(error) => Err(Unplanned::Failed(protocol_error(error))),
        }
    }
}

/// Removes one worktree by its plan. It asks to save or discard nothing: a
/// worktree that holds unsaved work by now is refused.
fn removal(plan: &RemovalPlan, scope: Scope, delete_branch: bool) -> Option<Removal> {
    Some(Removal {
        scope,
        item: plan.inspection.path.to_str()?.to_owned(),
        token: plan.inspection.token.clone()?,
        keep: Keep::Nothing,
        // A detached worktree has no branch to delete with it.
        delete_branch: delete_branch && plan.inspection.branch.is_some(),
    })
}

fn remove_planned(
    plan: &RemovalPlan,
    scope: Scope,
    project: Option<&str>,
    delete_branch: bool,
    context: &ServiceRequestContext,
) -> Result<Removed, Unremoved> {
    let failed = |ends: bool, error: AppError| Unremoved { error, ends };
    let removal = removal(plan, scope, delete_branch).ok_or_else(|| {
        failed(
            false,
            AppError::new("work_removal_refused", "its plan has nothing to confirm"),
        )
    })?;
    let mut daemon = Daemon::connect(context, true).map_err(|error| failed(true, error))?;
    let request = Request::Remove(Box::new(removal));
    match work_client::request(&mut daemon.client, request, REMOVE_TIMEOUT) {
        Ok(Response::Removed(removed)) => Ok(*removed),
        Ok(_) => Err(failed(
            true,
            AppError::new("work", "Unexpected Work board response"),
        )),
        Err(error) => Err(failed(ends(&error), unanswered(error, project))),
    }
}

/// Whether a removal's failure says that the next one would fail too.
fn ends(error: &ControlError) -> bool {
    !matches!(error, ControlError::Remote { code, .. } if of_one_worktree(*code))
}

/// Whether the daemon refused for what it found in one worktree. It refuses
/// all of them alike while it shuts down or recovers, and to a caller that
/// may remove none.
fn of_one_worktree(code: ProtocolErrorCode) -> bool {
    matches!(
        code,
        ProtocolErrorCode::InvalidRequest | ProtocolErrorCode::Internal
    )
}

/// The plan, or with `ran`, what the removal did. `explained` says that the
/// plan was already shown.
fn output(
    sorted: &Sorted,
    cleared: &Cleared,
    ran: Option<Ran<'_>>,
    explained: bool,
) -> CommandOutput {
    CommandOutput {
        command: "work.rm",
        data: json!({
            "plans": sorted.clear,
            "kept": sorted.kept,
            "removed": ran.map(|_| &cleared.removed),
            "failed": cleared.failed,
            "untried": cleared.untried,
        }),
        human: match ran {
            Some(ran) => cleared_human(sorted, cleared, ran, explained),
            None => sorted_human(sorted),
        },
    }
}

fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn worktrees(count: usize) -> String {
    counted(count, "worktree", "worktrees")
}

fn sorted_human(sorted: &Sorted) -> String {
    let mut sections = Vec::new();
    if sorted.clear.is_empty() {
        sections.push("No landed worktree can be removed without losing anything.".to_owned());
    } else {
        sections.push(format!(
            "{} landed and can be removed without losing anything:\n{}",
            worktrees(sorted.clear.len()),
            sorted
                .clear
                .iter()
                .map(|plan| {
                    let item = super::super::format::plain(&plan.item);
                    match plan.merged_pull_request {
                        Some(number) => format!("  {item}  merged in #{number}"),
                        None => format!("  {item}"),
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    sections.extend(kept_human("landed but would stay:", &sorted.kept));
    sections.join("\n\n")
}

fn kept_human(heading: &str, kept: &[Kept]) -> Option<String> {
    (!kept.is_empty()).then(|| {
        format!(
            "{} {heading}\n{}",
            worktrees(kept.len()),
            kept.iter()
                .map(|kept| {
                    format!(
                        "  {}: {}",
                        super::super::format::plain(&kept.item),
                        super::super::format::plain(&kept.reason)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        )
    })
}

fn cleared_human(sorted: &Sorted, cleared: &Cleared, ran: Ran<'_>, explained: bool) -> String {
    let program = ran.program;
    let project = ran.project.map(format_project).unwrap_or_default();
    let branches = cleared
        .removed
        .iter()
        .filter(|removed| removed.deleted_branch.is_some())
        .count();
    let mut first = format!("Removed {}", worktrees(cleared.removed.len()));
    if branches > 0 {
        first.push_str(&format!(" and {}", counted(branches, "branch", "branches")));
    }
    first.push('.');
    let mut sections = vec![first];
    let kept_branches = cleared
        .removed
        .iter()
        .filter_map(|removed| {
            let error = removed.branch_error.as_ref()?;
            Some(format!(
                "  {}: {}",
                removed.path.display(),
                super::super::format::plain(error)
            ))
        })
        .collect::<Vec<_>>();
    if !kept_branches.is_empty() {
        sections.push(format!(
            "Branches kept although their worktrees are gone:\n{}",
            kept_branches.join("\n")
        ));
    }
    let saved = cleared
        .removed
        .iter()
        .filter(|removed| removed.snapshot.is_some())
        .count();
    if saved > 0 {
        sections.push(format!(
            "Commits that {} had moved away from are kept. `{program} work snapshots{project}` lists where.",
            worktrees(saved)
        ));
    }
    if let Some(failed) = kept_human("couldn't be removed:", &cleared.failed) {
        let untried = match cleared.untried.len() {
            0 => String::new(),
            1 => "\n1 more wasn't tried.".to_owned(),
            more => format!("\n{more} more weren't tried."),
        };
        sections.push(format!(
            "{failed}{untried}\nRun `{program} work rm --landed{project} --dry-run` to see what is left."
        ));
    }
    if !sorted.kept.is_empty() {
        sections.push(format!(
            "{} more landed but {}{}.",
            sorted.kept.len(),
            if sorted.kept.len() == 1 {
                "stays"
            } else {
                "stay"
            },
            if explained {
                ""
            } else {
                "; --dry-run says why"
            }
        ));
    }
    sections.join("\n\n")
}

#[cfg(test)]
mod tests;
