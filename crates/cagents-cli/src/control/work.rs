//! `cagents work`: the daemon's board of every worktree and branch in
//! progress, newest activity first.
use super::fields::{Detail, Row, seconds, word};
use super::*;
use cagents::control::grammar::work::*;
use cagents::work::{
    Board, CheckOutcome, Column, Forge, Item, ItemKey, Keep, PullRequestState, Removal,
    RemovalPlan, Removed, Request, Response, Review, SavedSnapshot, Scope,
};
use cagents_work_client::{self as work_client, BOARD_TIMEOUT, FRESH_BOARD_TIMEOUT};

/// How long a board may wait on its first scan or a fresh rescan, on top of
/// daemon's own minute.
const PLAN_TIMEOUT: Duration = Duration::from_secs(90);
const FETCHED_PLAN_TIMEOUT: Duration = Duration::from_secs(150);
/// Removal inspects twice, or inspects and snapshots, then gives Git up to
/// ten minutes to delete the files.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// How many cards of each column a listing shows when no `--limit` says.
/// The rest are counted, in text and in `--json`.
const DEFAULT_LIMIT: usize = 10;

/// The hexadecimal digits of a head commit a card shows, as Git
/// abbreviates object names in its own listings.
const HEAD_DIGITS: usize = 12;

/// One connection to the daemon for a work command, which reads what the
/// command covers and then asks for it. Inside a hosted session the daemon
/// lets a connection read the board but change it only once it names its
/// authority, which a changing command's connection does first.
struct Daemon {
    client: ControlClient,
}

impl Daemon {
    fn connect(context: &ServiceRequestContext, changes: bool) -> Result<Self, AppError> {
        let mut client = context.connect()?;
        if changes && context.scoped() {
            client
                .authenticate(context.authority.clone())
                .map_err(protocol_error)?;
        }
        Ok(Self { client })
    }

    /// The projects a command covers: the open project `project` names, or
    /// else the one [`Self::here`] finds, or else every project.
    fn scope(&mut self, project: Option<PathBuf>) -> Result<Scope, AppError> {
        Ok(match project {
            Some(project) => Scope::Project(super::project_argument(project)?),
            None => self.here()?.map_or(Scope::All, Scope::Project),
        })
    }

    /// The open Git project containing the current directory, placed among
    /// the daemon's open projects as the daemon places a session's
    /// directory; none outside every one. A remote device's projects are not
    /// where this shell runs, so there it finds none.
    fn here(&mut self) -> Result<Option<PathBuf>, AppError> {
        if cagents::device::is_remote() {
            return Ok(None);
        }
        let Ok(directory) = std::env::current_dir() else {
            return Ok(None);
        };
        let (_, projects) = self
            .client
            .read_workspace_projects()
            .map_err(protocol_error)?;
        Ok(containing(&directory, &projects))
    }

    fn send(&mut self, request: Request, timeout: Duration) -> Result<Response, AppError> {
        self.send_with(request, timeout, protocol_error)
    }

    fn send_with(
        &mut self,
        request: Request,
        timeout: Duration,
        failed: impl FnOnce(ControlError) -> AppError,
    ) -> Result<Response, AppError> {
        work_client::request(&mut self.client, request, timeout).map_err(failed)
    }
}

/// The repository key of the open Git project `directory` is in. An open
/// folder has no worktrees, so it widens the listing like no project.
fn containing(
    directory: &Path,
    projects: &[cagents::workspace_model::ModelProject],
) -> Option<PathBuf> {
    let repository = cagents::project_location::place_among(directory, projects).project?;
    projects
        .iter()
        .any(|project| {
            project.repository == repository && project.kind == cagents::model::ProjectKind::Git
        })
        .then_some(repository)
}

/// A local worktree path can be resolved against this shell's filesystem.
/// For a device, expand its home directory and let its daemon resolve the
/// card, including any paths relative to the project's primary checkout.
fn item_argument(item: String) -> String {
    if cagents::device::is_remote() {
        return item_in(item, cagents::device::home().map(PathBuf::as_path), false);
    }
    item_in(
        item,
        std::env::var_os("HOME").as_deref().map(Path::new),
        true,
    )
}

fn item_in(item: String, home: Option<&Path>, local: bool) -> String {
    let expanded = home
        .zip(item.strip_prefix("~/"))
        .map(|(home, rest)| home.join(rest.trim_start_matches('/')));
    if !local {
        return expanded.map_or(item, |path| path.to_string_lossy().into_owned());
    }
    let expanded = expanded.as_deref().unwrap_or_else(|| Path::new(&item));
    if cagents::git_marker::present(&expanded.join(".git")).unwrap_or(false)
        && let Ok(canonical) = std::fs::canonicalize(expanded)
    {
        return canonical.to_string_lossy().into_owned();
    }
    item
}

pub(super) fn execute(command: WorkCommand) -> Result<CommandOutput, AppError> {
    execute_with_context(command, &ServiceRequestContext::capture())
}

pub(super) fn execute_with_context(
    command: WorkCommand,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    match command {
        WorkCommand::List(arguments) => list(arguments, context),
        WorkCommand::Pin {
            item,
            column,
            project,
        } => pin(item, Some(column), project, context),
        WorkCommand::Unpin { item, project } => pin(item, None, project, context),
        WorkCommand::Rm(arguments) => remove(arguments, context),
        WorkCommand::Snapshots { project, limit } => snapshots(project, limit, context),
        WorkCommand::Setup { command } => setup(command, context),
    }
}

fn resolve_primary_checkout(start: &Path) -> Result<PathBuf, AppError> {
    let cancel = cagents::process::CancellationToken::new();
    cagents::worktree_setup::primary_checkout(start, &cancel).map_err(setup_error)
}

fn setup_error(error: cagents::worktree_setup::SetupError) -> AppError {
    let code = match &error {
        cagents::worktree_setup::SetupError::TrustRequired => "work_setup_trust_required",
        cagents::worktree_setup::SetupError::ConfigChanged => "work_setup_config_changed",
        cagents::worktree_setup::SetupError::Cancelled => "work_setup_cancelled",
        cagents::worktree_setup::SetupError::Filesystem(_)
        | cagents::worktree_setup::SetupError::Invalid(_) => "work_setup",
    };
    AppError::new(code, error.to_string())
}

fn setup(
    command: WorkSetupCommand,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    if cagents::device::is_remote() {
        return Err(AppError::new(
            "work_setup_local_only",
            "Worktree setup operates on local checkouts; omit --device or use --device local",
        ));
    }
    let cancel = cagents::process::CancellationToken::new();
    match command {
        WorkSetupCommand::Show { project } => {
            let start = match project {
                Some(path) => path,
                None => std::env::current_dir()
                    .map_err(|error| AppError::new("work_setup", error.to_string()))?,
            };
            let primary = resolve_primary_checkout(&start)?;
            let plan = cagents::worktree_setup::load(&primary).map_err(setup_error)?;
            let Some(plan) = plan else {
                return Ok(CommandOutput {
                    command: "work.setup.show",
                    data: json!({
                        "primary": primary,
                        "configured": false,
                        "plan": null,
                        "requires_trust": false,
                        "trusted": true,
                    }),
                    human: format!("No .cagents/worktree.toml in {}", primary.display()),
                });
            };
            let requires_trust = plan.requires_trust();
            let trusted = cagents::worktree_setup::is_trusted(&primary, &plan, &cancel)
                .map_err(setup_error)?;
            let mut lines = vec![
                format!("Primary checkout: {}", primary.display()),
                format!("Fingerprint: {}", plan.fingerprint),
                format!(
                    "Trust: {}",
                    if !requires_trust {
                        "not required (copy-only)"
                    } else if trusted {
                        "trusted"
                    } else {
                        "untrusted (run `cagents work setup trust` to approve)"
                    }
                ),
            ];
            if !plan.copy.is_empty() {
                lines.push(format!("Copy patterns ({}):", plan.copy.len()));
                for pattern in &plan.copy {
                    lines.push(format!("  - {pattern}"));
                }
            }
            if !plan.commands.is_empty() {
                lines.push(format!("Setup commands ({}):", plan.commands.len()));
                for cmd in &plan.commands {
                    lines.push(format!("  - {cmd}"));
                }
            }
            Ok(CommandOutput {
                command: "work.setup.show",
                data: json!({
                    "primary": primary,
                    "configured": true,
                    "plan": plan,
                    "requires_trust": requires_trust,
                    "trusted": trusted,
                }),
                human: lines.join("\n"),
            })
        }
        WorkSetupCommand::Trust {
            project,
            fingerprint,
        } => {
            if context.scoped() {
                return Err(AppError::new(
                    "work_setup_user_only",
                    "Trusting .cagents/worktree.toml requires the user's local CLI, outside a hosted agent session",
                ));
            }
            let start = match project {
                Some(path) => path,
                None => std::env::current_dir()
                    .map_err(|error| AppError::new("work_setup", error.to_string()))?,
            };
            let primary = resolve_primary_checkout(&start)?;
            let plan = cagents::worktree_setup::load(&primary)
                .map_err(setup_error)?
                .ok_or_else(|| {
                    AppError::new(
                        "work_setup",
                        format!("No .cagents/worktree.toml in {}", primary.display()),
                    )
                })?;
            if let Some(expected) = fingerprint
                && expected != plan.fingerprint
            {
                return Err(AppError::new(
                    "work_setup_config_changed",
                    format!(
                        "Worktree setup fingerprint mismatch: expected {expected}, found {}; review `.cagents/worktree.toml` again",
                        plan.fingerprint
                    ),
                ));
            }
            cagents::worktree_setup::trust(&primary, &plan, &cancel).map_err(setup_error)?;
            Ok(CommandOutput {
                command: "work.setup.trust",
                data: json!({
                    "primary": primary,
                    "fingerprint": plan.fingerprint,
                    "trusted": true,
                }),
                human: format!(
                    "Trusted .cagents/worktree.toml ({}) in {}",
                    plan.fingerprint,
                    primary.display()
                ),
            })
        }
        WorkSetupCommand::Untrust { project } => {
            if context.scoped() {
                return Err(AppError::new(
                    "work_setup_user_only",
                    "Revoking .cagents/worktree.toml trust requires the user's local CLI, outside a hosted agent session",
                ));
            }
            let start = match project {
                Some(path) => path,
                None => std::env::current_dir()
                    .map_err(|error| AppError::new("work_setup", error.to_string()))?,
            };
            let primary = resolve_primary_checkout(&start)?;
            let revoked =
                cagents::worktree_setup::untrust(&primary, &cancel).map_err(setup_error)?;
            let human = if revoked {
                format!(
                    "Revoked .cagents/worktree.toml trust in {}",
                    primary.display()
                )
            } else {
                format!(
                    "No .cagents/worktree.toml trust recorded in {}",
                    primary.display()
                )
            };
            Ok(CommandOutput {
                command: "work.setup.untrust",
                data: json!({
                    "primary": primary,
                    "revoked": revoked,
                    "trusted": false,
                }),
                human,
            })
        }
        WorkSetupCommand::Prepare {
            worktree,
            project,
            skip,
        } => {
            let start = project.as_deref().unwrap_or(worktree.as_path());
            let primary = resolve_primary_checkout(start)?;
            let Some(plan) = cagents::worktree_setup::load(&primary).map_err(setup_error)? else {
                return Ok(CommandOutput {
                    command: "work.setup.prepare",
                    data: json!({
                        "primary": primary,
                        "worktree": worktree,
                        "configured": false,
                        "prepared": null,
                    }),
                    human: format!("No .cagents/worktree.toml in {}", primary.display()),
                });
            };
            let prepared =
                cagents::worktree_setup::prepare(&primary, &worktree, &plan, skip, &cancel)
                    .map_err(setup_error)?;
            let mut lines = Vec::new();
            if prepared.skipped {
                lines.push(format!("Skipped worktree setup for {}", worktree.display()));
            } else {
                lines.push(format!(
                    "Prepared {} ({} copied, {} skipped, {} missing)",
                    worktree.display(),
                    prepared.copied.len(),
                    prepared.skipped_paths.len(),
                    prepared.missing_patterns.len()
                ));
                if let Some(command) = &prepared.command {
                    lines.push(format!("Setup command:\n{command}"));
                }
            }
            Ok(CommandOutput {
                command: "work.setup.prepare",
                data: json!({
                    "primary": primary,
                    "worktree": worktree,
                    "configured": true,
                    "fingerprint": plan.fingerprint,
                    "prepared": prepared,
                }),
                human: lines.join("\n"),
            })
        }
        WorkSetupCommand::Run {
            worktree,
            project,
            skip,
        } => {
            let start = project.as_deref().unwrap_or(worktree.as_path());
            let primary = resolve_primary_checkout(start)?;
            let Some(plan) = cagents::worktree_setup::load(&primary).map_err(setup_error)? else {
                return Ok(CommandOutput {
                    command: "work.setup.run",
                    data: json!({
                        "primary": primary,
                        "worktree": worktree,
                        "configured": false,
                        "executed": false,
                        "prepared": null,
                    }),
                    human: format!("No .cagents/worktree.toml in {}", primary.display()),
                });
            };
            let prepared =
                cagents::worktree_setup::prepare(&primary, &worktree, &plan, skip, &cancel)
                    .map_err(setup_error)?;
            if prepared.skipped {
                return Ok(CommandOutput {
                    command: "work.setup.run",
                    data: json!({
                        "primary": primary,
                        "worktree": worktree,
                        "configured": true,
                        "fingerprint": plan.fingerprint,
                        "executed": false,
                        "prepared": prepared,
                    }),
                    human: format!("Skipped worktree setup for {}", worktree.display()),
                });
            }
            let Some(recipe) = prepared.command.as_deref() else {
                return Ok(CommandOutput {
                    command: "work.setup.run",
                    data: json!({
                        "primary": primary,
                        "worktree": worktree,
                        "configured": true,
                        "fingerprint": plan.fingerprint,
                        "executed": false,
                        "prepared": prepared,
                    }),
                    human: format!(
                        "Prepared {} ({} copied, {} skipped, {} missing); no setup commands configured",
                        worktree.display(),
                        prepared.copied.len(),
                        prepared.skipped_paths.len(),
                        prepared.missing_patterns.len()
                    ),
                });
            };
            let mut command = std::process::Command::new("/bin/sh");
            command.arg("-c").arg(recipe).current_dir(&worktree);
            for key in [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_COMMON_DIR",
                "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                "GIT_PREFIX",
            ] {
                command.env_remove(key);
            }
            let output = command.output().map_err(|error| {
                AppError::new(
                    "work_setup_failed",
                    format!("Failed to launch worktree setup command: {error}"),
                )
            })?;
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let exit_code = output.status.code();
            if !output.status.success() {
                let detail = stderr.trim();
                let message = if detail.is_empty() {
                    format!(
                        "Worktree setup command failed in {} (status: {}); worktree and completed copies were kept",
                        worktree.display(),
                        output.status
                    )
                } else {
                    format!(
                        "Worktree setup command failed in {} (status: {}): {detail}",
                        worktree.display(),
                        output.status
                    )
                };
                return Err(AppError::new("work_setup_failed", message));
            }
            let mut lines = vec![format!(
                "Completed worktree setup in {} ({} copied, {} skipped, {} missing)",
                worktree.display(),
                prepared.copied.len(),
                prepared.skipped_paths.len(),
                prepared.missing_patterns.len()
            )];
            if !stdout.trim().is_empty() {
                lines.push(stdout.trim_end().to_owned());
            }
            Ok(CommandOutput {
                command: "work.setup.run",
                data: json!({
                    "primary": primary,
                    "worktree": worktree,
                    "configured": true,
                    "fingerprint": plan.fingerprint,
                    "executed": true,
                    "exit_code": exit_code,
                    "stdout": stdout,
                    "stderr": stderr,
                    "prepared": prepared,
                }),
                human: lines.join("\n"),
            })
        }
    }
}

fn remove(
    arguments: RemoveArgs,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut daemon = Daemon::connect(context, false)?;
    let scope = daemon.scope(arguments.project)?;
    let item = item_argument(arguments.item);
    let request = Request::RemovalPlan {
        scope: scope.clone(),
        item: item.clone(),
        fetch: arguments.fetch,
    };
    let timeout = if arguments.fetch {
        FETCHED_PLAN_TIMEOUT
    } else {
        PLAN_TIMEOUT
    };
    let Response::RemovalPlan(plan) = daemon.send(request, timeout)? else {
        return Err(AppError::new("work", "Unexpected Work board response"));
    };
    // The removal, which may take minutes, asks on a connection of its own.
    drop(daemon);
    let described = plan_human(&plan);
    if arguments.dry_run {
        return Ok(CommandOutput {
            command: "work.rm",
            data: json!({ "plan": plan, "removed": null }),
            human: described,
        });
    }
    let keep = if arguments.snapshot {
        Keep::Snapshot
    } else if arguments.discard {
        Keep::Discard
    } else {
        Keep::Nothing
    };
    plan.permits(keep, arguments.delete_branch)
        .map_err(|reason| {
            AppError::new("work_removal_refused", format!("{described}\n\n{reason}"))
        })?;
    let token = match (arguments.token, plan.inspection.token.clone()) {
        (Some(expected), Some(current)) if expected != current => {
            return Err(AppError::new(
                "work_removal_changed",
                format!(
                    "{described}\n\nThe worktree changed since the plan with that token; review this plan and retry"
                ),
            ));
        }
        (_, Some(current)) => current,
        (_, None) => return Err(AppError::new("work_removal_refused", described)),
    };
    // This command's own working directory would refuse the removal.
    if local_directory().is_some_and(|directory| directory.starts_with(&plan.inspection.path)) {
        return Err(AppError::new(
            "work_removal_refused",
            format!("{described}\n\nThis shell is inside the worktree; leave it and retry"),
        ));
    }
    if !arguments.yes {
        return Err(AppError::new(
            "work_removal_unconfirmed",
            format!("{described}\n\nPass --yes to remove it, or --dry-run to only see this plan"),
        ));
    }
    let request = Request::Remove(Box::new(Removal {
        scope,
        item,
        token,
        keep,
        delete_branch: arguments.delete_branch,
    }));
    let unanswered = |error: ControlError| match error {
        ControlError::ReplyTimeout { .. } | ControlError::ConnectionClosed => {
            let program = super::format::program();
            AppError::new(
                "work_removal_unanswered",
                format!(
                    "{error}. The removal may still finish. Check `{program} work list` and look for saved changes in `{program} work snapshots`."
                ),
            )
        }
        error => protocol_error(error),
    };
    let Response::Removed(removed) =
        Daemon::connect(context, true)?.send_with(request, REMOVE_TIMEOUT, unanswered)?
    else {
        return Err(AppError::new("work", "Unexpected Work board response"));
    };
    Ok(CommandOutput {
        command: "work.rm",
        human: removed_human(&removed),
        data: json!({ "plan": plan, "removed": removed }),
    })
}

fn snapshots(
    project: Option<PathBuf>,
    limit: Option<usize>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut daemon = Daemon::connect(context, false)?;
    let mut again = format!("{} work snapshots", super::format::program());
    if let Some(project) = &project {
        again.push_str(" --project ");
        again.push_str(&super::format::shell_word(&project.display().to_string()));
    }
    let request = Request::Snapshots {
        scope: daemon.scope(project)?,
    };
    let Response::Snapshots(snapshots) = daemon.send(request, BOARD_TIMEOUT)? else {
        return Err(AppError::new("work", "Unexpected Work board response"));
    };
    Ok(snapshots_output(
        snapshots,
        limit,
        &again,
        cagents::chat::now_ms().unwrap_or_default(),
    ))
}

/// `snapshots`, newest first as the daemon gives them, as `--limit` cuts them: the human page ends
/// by saying how to list the rest, and scripts get all of them unless they
/// ask for fewer. `again` is the command that listed them.
fn snapshots_output(
    snapshots: Vec<SavedSnapshot>,
    limit: Option<usize>,
    again: &str,
    now_ms: u64,
) -> CommandOutput {
    let shown = super::budget::rows(limit).min(snapshots.len());
    let omitted = snapshots.len() - shown;
    let mut human = snapshots_human(&snapshots[..shown], super::budget::line_width(), now_ms);
    if let Some(ending) = super::budget::ending(omitted, ["snapshot", "snapshots"], again) {
        human.push('\n');
        human.push_str(&ending);
    }
    let data = match limit {
        Some(_) => json!({ "snapshots": &snapshots[..shown], "omitted": omitted }),
        None => json!({ "snapshots": snapshots }),
    };
    CommandOutput {
        command: "work.snapshots",
        data,
        human,
    }
}

/// The plan's verdict, then what it counted and what removal deletes.
fn plan_human(plan: &RemovalPlan) -> String {
    let inspection = &plan.inspection;
    let mut lines = vec![
        format!(
            "{} in {}: {}",
            super::format::plain(&plan.item),
            super::format::plain(&plan.project_name),
            inspection.path.display()
        ),
        plan.summary(),
    ];
    if let Some(number) = plan.merged_pull_request {
        lines.push(format!("Pull request #{number} merged at this commit."));
    }
    if inspection.staged + inspection.modified + inspection.untracked > 0 {
        lines.push(format!(
            "Changes: {} staged, {} modified, {} untracked ({})",
            inspection.staged,
            inspection.modified,
            inspection.untracked,
            super::format::size(inspection.untracked_bytes)
        ));
    }
    let listed = |title: &str, paths: &[String]| {
        (!paths.is_empty()).then(|| {
            format!(
                "{title}:\n{}",
                paths
                    .iter()
                    .map(|path| format!("  {}", super::format::plain(path)))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        })
    };
    lines.extend(listed(
        "Changed on their way into Git, so no snapshot keeps them",
        &inspection.filtered,
    ));
    lines.extend(listed(
        "Repositories inside it, deleted whole",
        &inspection.nested,
    ));
    if inspection.ignored_total > 0 {
        let shown = inspection
            .ignored
            .iter()
            .map(|entry| {
                if entry.directory {
                    format!("{}/", entry.path.trim_end_matches('/'))
                } else {
                    entry.path.clone()
                }
            })
            .collect::<Vec<_>>();
        let mut section = listed(
            &format!("Ignored, deleted with it ({})", inspection.ignored_total),
            &shown,
        )
        .unwrap_or_default();
        let hidden = (inspection.ignored_total as usize).saturating_sub(shown.len());
        if hidden > 0 {
            section.push_str(&format!("\n  and {hidden} more"));
        }
        lines.push(section);
    }
    lines.join("\n")
}

fn removed_human(removed: &Removed) -> String {
    let mut lines = vec![format!("Removed {}", removed.path.display())];
    if let Some(snapshot) = &removed.snapshot {
        lines.push(format!(
            "Unsaved work is in {}; restore it with `git stash apply --index {}`",
            snapshot.refname, snapshot.refname
        ));
    }
    if let Some(branch) = &removed.deleted_branch {
        lines.push(format!("Deleted branch {}", super::format::plain(branch)));
    }
    if let Some(error) = &removed.branch_error {
        lines.push(format!(
            "The branch was kept: {}",
            super::format::plain(error)
        ));
    }
    lines.join("\n")
}

/// `snapshots` in a table whose lines fit in `width` columns, what each
/// was taken of cut to fit, then their worktrees.
fn snapshots_human(snapshots: &[SavedSnapshot], width: usize, now_ms: u64) -> String {
    super::budget::fitted_table(
        ["SNAPSHOT", "PROJECT", "TAKEN", "OF", "WORKTREE"],
        snapshots
            .iter()
            .map(|snapshot| {
                [
                    snapshot.refname.clone(),
                    snapshot.project_name.clone(),
                    snapshot.created_at_unix_ms.map_or_else(
                        || "-".to_owned(),
                        |at| super::format::relative_time(at, now_ms),
                    ),
                    snapshot
                        .subject
                        .strip_prefix("WIP on ")
                        .unwrap_or(&snapshot.subject)
                        .to_owned(),
                    snapshot.worktree.as_ref().map_or_else(
                        || "-".to_owned(),
                        |path| super::format::location(path, None),
                    ),
                ]
            })
            .collect(),
        super::budget::Fit {
            flex: 3,
            paths: &[4],
        },
        width,
        "No snapshots",
    )
}

fn list(
    arguments: WorkListArgs,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut daemon = Daemon::connect(context, false)?;
    let placed = match (&arguments.project, arguments.all) {
        (None, false) => daemon.here()?,
        _ => None,
    };
    let program = super::format::program();
    let named = arguments
        .project
        .as_ref()
        .map(|project| super::format::shell_word(&project.display().to_string()));
    let scope = match (arguments.project, placed.clone()) {
        (Some(project), _) => Scope::Project(super::project_argument(project)?),
        (None, Some(repository)) => Scope::Project(repository),
        (None, None) => Scope::All,
    };
    let request = Request::Board {
        scope: scope.clone(),
        fresh: arguments.fresh,
    };
    let timeout = if arguments.fresh {
        FRESH_BOARD_TIMEOUT
    } else {
        BOARD_TIMEOUT
    };
    let Response::Board(mut board) = daemon.send(request, timeout)? else {
        return Err(AppError::new("work", "Unexpected Work board response"));
    };
    if let Some(column) = arguments.column {
        board.items.retain(|item| item.column == column);
    }
    // The card of the worktree this shell is in is always listed.
    let current =
        local_directory().and_then(|directory| current_worktree(&board.items, &directory));
    let listing = Listing {
        column: arguments.column,
        limit: arguments.limit.unwrap_or(DEFAULT_LIMIT),
        program: &program,
        project: named.as_deref(),
        all: arguments.all,
        placed: placed.is_some(),
        current: current.as_deref(),
    };
    Ok(super::format::listing_output(
        "work.list",
        board,
        super::human_output(),
        |board| {
            board_human(
                &board,
                &listing,
                cagents::chat::now_ms().unwrap_or_default(),
            )
        },
        |board| {
            let cards = listing.select(&board.items);
            board_json(&board, &scope, &cards, &arguments.fields)
        },
    ))
}

fn local_directory() -> Option<PathBuf> {
    if cagents::device::is_remote() {
        return None;
    }
    std::env::current_dir().and_then(std::fs::canonicalize).ok()
}

fn pin(
    item: String,
    column: Option<Column>,
    project: Option<PathBuf>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut daemon = Daemon::connect(context, true)?;
    let request = Request::Pin {
        scope: daemon.scope(project)?,
        item: item_argument(item),
        column,
    };
    let Response::Pinned(item) = daemon.send(request, BOARD_TIMEOUT)? else {
        return Err(AppError::new("work", "Unexpected Work board response"));
    };
    let human = match column {
        Some(column) => format!("Pinned {} to {}", item.label(), column.label()),
        None => format!(
            "Unpinned {}; it is in {}",
            item.label(),
            item.column.label()
        ),
    };
    Ok(CommandOutput {
        command: if column.is_some() {
            "work.pin"
        } else {
            "work.unpin"
        },
        data: json!({ "item": item }),
        human,
    })
}

/// How a board is listed: the column it was filtered to, how many cards
/// of each column to show, how the command that listed it named this
/// program and its projects, so a hint can extend it, whether its project
/// was the current directory's, and that directory.
struct Listing<'a> {
    column: Option<Column>,
    limit: usize,
    program: &'a str,
    /// `--project`'s value, quoted for the shell.
    project: Option<&'a str>,
    all: bool,
    placed: bool,
    /// The worktree this shell is in, if the board has its card.
    current: Option<&'a Path>,
}

struct ListedCards<'a> {
    visible: Vec<&'a Item>,
    omitted: BTreeMap<Column, usize>,
}

impl Listing<'_> {
    /// Keep the newest cards of each column and the current checkout's card.
    /// The visible cards stay in board order.
    fn select<'a>(&self, items: &'a [Item]) -> ListedCards<'a> {
        let mut cards = ListedCards {
            visible: Vec::new(),
            omitted: BTreeMap::new(),
        };
        if self.limit == 0 {
            cards.visible.extend(items);
            return cards;
        }
        let mut seen = std::collections::HashMap::<Column, usize>::new();
        for item in items {
            let count = seen.entry(item.column).or_default();
            if *count < self.limit
                || item
                    .worktree
                    .as_ref()
                    .is_some_and(|worktree| self.current == Some(worktree.path.as_path()))
            {
                cards.visible.push(item);
            } else {
                *cards.omitted.entry(item.column).or_default() += 1;
            }
            *count += 1;
        }
        cards
    }
}

/// The listed board as `--json` reports it: the scope it was asked for,
/// each project once, with the default branch its cards compare against,
/// and the cards the listing shows, newest activity first, as compact rows.
/// `omitted` counts the cards of each column the limit left out. With
/// `selected` fields, only the cards, with only those fields, and `omitted`.
fn board_json(
    board: &Board,
    scope: &Scope,
    listed: &ListedCards<'_>,
    selected: &[String],
) -> Value {
    let bases: std::collections::HashMap<&Path, Option<&str>> = board
        .projects
        .iter()
        .map(|project| (project.repository.as_path(), project.base.as_deref()))
        .collect();
    let detail = Detail::of(selected);
    let cards: Vec<Value> = listed
        .visible
        .iter()
        .map(|item| {
            card_json(
                item,
                bases.get(item.project.as_path()).copied().flatten(),
                detail,
            )
        })
        .collect();
    if detail == Detail::Complete {
        return Row::new(Detail::Sparse)
            .put("cards", super::fields::select(cards, selected))
            .put("omitted", &listed.omitted)
            .into_value();
    }
    let projects: Vec<Value> = board
        .projects
        .iter()
        .map(|project| {
            let (forge, forge_error) = match &project.forge {
                Forge::Pending => ("pending", None),
                Forge::NotGitHub => ("not_github", None),
                Forge::Unavailable { reason } => ("unavailable", Some(reason)),
                Forge::Synced { error, .. } => ("synced", error.as_ref()),
            };
            Row::new(Detail::Sparse)
                .put("name", &project.name)
                .put("root", &project.root)
                .put("base", &project.base)
                .put("forge", forge)
                .put("forge_error", forge_error)
                .put("scan_error", &project.scan_error)
                .into_value()
        })
        .collect();
    Row::new(Detail::Sparse)
        .put("scope", word(scope))
        .put("projects", projects)
        .put("stale_after_days", board.stale_after_days)
        .put("linear_unavailable", &board.linear_unavailable)
        .put("cards", cards)
        .put("omitted", &listed.omitted)
        .into_value()
}

/// Whether the card's commit is missing from its pull request: for an open
/// one as the board marks it, unknown until Git has answered; for a
/// finished one, whether anything local is left beyond it.
fn unpushed(
    pull: &cagents::work::PullRequest,
    comparison: Option<cagents::work::HeadComparison>,
) -> Option<bool> {
    match pull.state {
        PullRequestState::Open => comparison.and_then(|compared| compared.unpushed),
        _ => Some(!pull.contains_local_head),
    }
}

/// A card as a compact row. `card` is how commands name it: its branch, or
/// its worktree's path when the branch is another card's or there is none,
/// and then `branch` names the branch it has. `base` appears only where it
/// is not the project's. Its pull request carries its number, title, state
/// unless open, check outcome and review, `unpushed` when the local head is
/// not in it and, while it is open, `unpulled` when it has commits the
/// local head lacks; neither is said while Git has not answered. Its
/// sessions their ID and state, which a terminal
/// with no observed agent does not have. `active_at` is in Unix seconds.
fn card_json(item: &Item, project_base: Option<&str>, detail: Detail) -> Value {
    let card = match &item.key {
        ItemKey::Branch(identity) if cagents::work::branch_name(identity).to_str().is_none() => {
            item.key.storage_key()
        }
        _ => item.label(),
    };
    let comparison = item.comparison.as_ref();
    let dirty = item.dirty.as_ref();
    let pull_request = item.pull_request.as_ref().map(|pull| {
        Row::new(detail)
            .put("number", pull.number)
            .put("title", &pull.title)
            .put_unless(
                "state",
                word(pull.state),
                pull.state == PullRequestState::Open,
            )
            .put("draft", pull.draft)
            .put("checks", pull.checks.and_then(|checks| checks.outcome()))
            .put("review", pull.review)
            .put("unpushed", unpushed(pull, item.head_comparison))
            .put(
                "unpulled",
                item.head_comparison.and_then(|compared| compared.unpulled),
            )
            .into_value()
    });
    let ticket = item.linear.as_ref().map(|ticket| {
        Row::new(detail)
            .put("identifier", &ticket.identifier)
            .put("title", &ticket.title)
            .into_value()
    });
    let sessions: Vec<Value> = item
        .sessions
        .iter()
        .map(|session| {
            Row::new(detail)
                .put("id", session.id)
                .put("state", session.state.observed(session.provider).map(word))
                .into_value()
        })
        .collect();
    Row::new(detail)
        .put("card", &card)
        .put("project", &item.project_name)
        .put("column", item.column)
        .put_unless("derived", item.derived, item.derived == item.column)
        .put("pinned", item.pinned)
        .put_unless(
            "branch",
            &item.branch,
            item.branch.as_ref().is_some_and(|branch| *branch == card),
        )
        .put(
            "worktree",
            item.worktree.as_ref().map(|worktree| &worktree.path),
        )
        .put(
            "primary",
            item.worktree
                .as_ref()
                .is_some_and(|worktree| worktree.primary),
        )
        .put(
            "locked",
            item.worktree
                .as_ref()
                .is_some_and(|worktree| worktree.locked),
        )
        .put(
            "head",
            item.head
                .as_ref()
                .map(|head| super::format::prefix(&head.oid, HEAD_DIGITS)),
        )
        .put_unless(
            "base",
            comparison.map(|comparison| comparison.base.as_str()),
            comparison.is_some_and(|comparison| Some(comparison.base.as_str()) == project_base),
        )
        .count("ahead", comparison.map_or(0, |comparison| comparison.ahead))
        .count(
            "behind",
            comparison.map_or(0, |comparison| comparison.behind),
        )
        .count("changed_paths", dirty.map_or(0, |dirty| dirty.paths))
        .count(
            "conflicted_paths",
            dirty.map_or(0, |dirty| dirty.conflicted),
        )
        .put("pull_request", pull_request)
        .put("ticket", ticket)
        .put("sessions", sessions)
        .put(
            "active_at",
            item.last_activity
                .map(|activity| seconds(activity.at_unix_ms)),
        )
        .put("error", &item.error)
        .into_value()
}

/// The worktree of `items` that holds `directory`: the innermost, since a
/// project's linked worktrees usually sit inside its primary checkout.
fn current_worktree(items: &[Item], directory: &Path) -> Option<PathBuf> {
    items
        .iter()
        .filter_map(|item| item.worktree.as_ref())
        .map(|worktree| &worktree.path)
        .filter(|path| directory.starts_with(path))
        .max_by_key(|path| path.components().count())
        .cloned()
}

const HEADERS: [&str; 9] = [
    "CARD",
    "PROJECT",
    "ACTIVITY",
    "BASE",
    "CHANGES",
    "PULL REQUEST",
    "TICKET",
    "SESSIONS",
    "WORKTREE",
];

/// One table per column, in board order, the newest `limit` cards of each,
/// then what kept any project from being read in full and what to run next.
/// A project every card shares is named once, with where it is, rather than
/// on every row, and its worktrees are shown relative to it; across projects
/// each row names its own and shows its worktree in full.
fn board_human(board: &Board, listing: &Listing<'_>, now_ms: u64) -> String {
    let cards = listing.select(&board.items);
    let single = match board.projects.as_slice() {
        [project] => Some(project),
        _ => board
            .items
            .first()
            .filter(|first| board.items.iter().all(|item| item.project == first.project))
            .and_then(|first| {
                board
                    .projects
                    .iter()
                    .find(|project| project.repository == first.project)
            }),
    };
    let root = single.and_then(|project| project.root.as_deref());
    let (columns, rows): (Vec<_>, Vec<_>) = Column::ALL
        .into_iter()
        .filter_map(|column| {
            let rows: Vec<_> = cards
                .visible
                .iter()
                .filter(|item| item.column == column)
                .map(|item| {
                    let mut row = row(item, root, now_ms);
                    if single.is_some() {
                        row[1].clear();
                    }
                    row
                })
                .collect();
            (!rows.is_empty()).then_some((column, rows))
        })
        .unzip();
    let kept = super::format::columns_in_use(&rows.concat());
    let mut sections = Vec::new();
    for (column, rows) in columns.iter().zip(rows) {
        let count = match cards.omitted.get(column) {
            Some(omitted) => format!("{} of {}", rows.len(), rows.len() + omitted),
            None => rows.len().to_string(),
        };
        sections.push(format!(
            "{} ({count})\n{}",
            column.label().to_uppercase(),
            super::format::table_of(HEADERS, rows, kept, ""),
        ));
    }
    if sections.is_empty() {
        let mut empty = match listing.column {
            Some(column) => format!("No cards in {}", column.label()),
            None => "No cards".into(),
        };
        if let Some(project) = single {
            empty.push_str(&format!(
                " in project {}",
                super::format::plain(&project.name)
            ));
        }
        sections.push(empty);
    }
    let notes = board
        .projects
        .iter()
        .flat_map(|project| {
            let name = super::format::plain(&project.name);
            let scan = project.scan_error.as_deref().map(|error| {
                format!(
                    "{name}: Git could not be read: {}",
                    super::format::plain(&super::format::home_shortened(error))
                )
            });
            let forge = match &project.forge {
                Forge::Unavailable { reason } => Some(format!(
                    "{name}: GitHub is unavailable: {}",
                    super::format::plain(reason)
                )),
                Forge::Synced {
                    at_unix_ms,
                    error: Some(error),
                } => Some(format!(
                    "{name}: pull requests are from {}; GitHub failed since: {}",
                    super::format::relative_time(*at_unix_ms, now_ms),
                    super::format::plain(error)
                )),
                Forge::Pending | Forge::NotGitHub | Forge::Synced { error: None, .. } => None,
            };
            scan.into_iter().chain(forge)
        })
        .chain(board.items.iter().filter_map(|item| {
            let error = item.error.as_deref()?;
            let name = match &item.key {
                ItemKey::Worktree(path) => super::format::location(path, root),
                ItemKey::Branch(_) => item.label(),
            };
            Some(format!(
                "{}: its changes could not be read: {}",
                super::format::plain(&name),
                super::format::plain(&super::format::home_shortened(error))
            ))
        }))
        .chain(board.linear_unavailable.as_deref().map(|reason| {
            format!(
                "Linear tickets could not be looked up: {}",
                super::format::plain(reason)
            )
        }))
        .collect::<Vec<_>>();
    let mut footer = Vec::new();
    if let Some(project) = single.filter(|_| !board.items.is_empty()) {
        let name = super::format::plain(&project.name);
        footer.push(match root {
            Some(root) => format!(
                "(project {name} at {})",
                super::format::location(root, None)
            ),
            None => format!("(project {name})"),
        });
    }
    let program = listing.program;
    let projects = match (listing.project, listing.all) {
        (Some(project), _) => format!(" --project {project}"),
        (None, true) => " --all".into(),
        (None, false) => String::new(),
    };
    let command = format!("{program} work{projects}");
    let mut steps: Vec<(String, &str)> = Vec::new();
    // One column to finish: the one listed, or the only one cut short.
    let rest = match (listing.column, cards.omitted.len()) {
        (None, 1) => cards.omitted.keys().next().copied(),
        (column, _) => column,
    };
    match rest {
        _ if cards.omitted.is_empty() => {}
        Some(column) => steps.push((
            format!(
                "{command} --column {} --limit 0",
                column.as_str().replace('_', "-")
            ),
            "lists the rest",
        )),
        None => steps.push((
            format!("{command} --column COLUMN --limit 0"),
            "lists a whole column",
        )),
    }
    if listing.placed {
        steps.push((format!("{program} work --all"), "lists every project"));
    }
    if columns.contains(&Column::Landed) {
        // Removal looks in this directory's project unless told otherwise.
        let project = match (single, listing.project) {
            (_, Some(project)) => format!(" --project {project}"),
            (Some(project), None) if listing.all => {
                format!(" --project {}", super::format::shell_word(&project.name))
            }
            (Some(_), None) => String::new(),
            (None, None) => " --project PROJECT".into(),
        };
        steps.push((
            format!("{program} work rm CARD{project} --dry-run"),
            "shows what removing a landed worktree loses",
        ));
    }
    if !notes.is_empty() {
        sections.push(notes.join("\n"));
    }
    let mut human = sections.join("\n\n");
    for line in footer {
        human.push('\n');
        human.push_str(&line);
    }
    if !steps.is_empty() {
        human.push('\n');
        human.push_str(&super::format::hint(&steps));
    }
    human
}

/// A card's cells. `root` is the primary checkout of the one project a
/// listing shows, which its worktree is shown relative to; across projects
/// the worktree is shown in full.
fn row(item: &Item, root: Option<&Path>, now_ms: u64) -> [String; 9] {
    // A detached worktree's card is named by its path, which its WORKTREE
    // cell already shows.
    let mut card = match &item.key {
        ItemKey::Worktree(_) => "(detached)".to_owned(),
        ItemKey::Branch(_) => item.label(),
    };
    if item.pinned {
        card.push_str(" (pinned)");
    }
    let activity = item.last_activity.map_or_else(
        || "-".to_owned(),
        |activity| super::format::relative_time(activity.at_unix_ms, now_ms),
    );
    let base = item.comparison.as_ref().map_or_else(
        || "-".to_owned(),
        |comparison| format!("+{} -{}", comparison.ahead, comparison.behind),
    );
    let changes = match &item.dirty {
        Some(dirty) if dirty.conflicted > 0 => {
            format!("{} ({} conflicted)", dirty.paths, dirty.conflicted)
        }
        Some(dirty) if dirty.paths > 0 => dirty.paths.to_string(),
        Some(_) => "clean".into(),
        None => "-".into(),
    };
    let pull_request = item.pull_request.as_ref().map_or_else(
        || "-".to_owned(),
        |pull_request| {
            let mut parts = vec![format!(
                "#{} {}",
                pull_request.number,
                match (pull_request.state, pull_request.draft) {
                    (PullRequestState::Open, true) => "draft",
                    (PullRequestState::Open, false) => "open",
                    (PullRequestState::Closed, true) => "closed draft",
                    (PullRequestState::Closed, false) => "closed",
                    (PullRequestState::Merged, _) => "merged",
                }
            )];
            if let Some(outcome) = pull_request.checks.and_then(|checks| checks.outcome()) {
                parts.push(
                    match outcome {
                        CheckOutcome::Passing => "checks pass",
                        CheckOutcome::Pending => "checks pending",
                        CheckOutcome::Failing => "checks fail",
                        CheckOutcome::Cancelled => "checks cancelled",
                        CheckOutcome::Skipped => "checks skipped",
                    }
                    .into(),
                );
            }
            if let Some(review) = pull_request.review {
                parts.push(
                    match review {
                        Review::Approved => "approved",
                        Review::ChangesRequested => "changes requested",
                        Review::Required => "review required",
                    }
                    .into(),
                );
            }
            parts.join(", ")
        },
    );
    let ticket = item
        .linear
        .as_ref()
        .and_then(|ticket| ticket.identifier.clone())
        .unwrap_or_else(|| "-".into());
    [
        card,
        item.project_name.clone(),
        activity,
        base,
        changes,
        pull_request,
        ticket,
        sessions(&item.sessions),
        item.worktree.as_ref().map_or_else(
            || "-".to_owned(),
            |worktree| super::format::location(&worktree.path, root),
        ),
    ]
}

/// A card's sessions counted by what they are doing, busiest first:
/// "2 working, 3 idle", then terminals with no observed agent, which have
/// no state: "1 shell". `cagents ls` lists them.
fn sessions(sessions: &[cagents::work::Session]) -> String {
    use cagents::agent::ActivityState;
    let count = |of: fn(Option<ActivityState>) -> bool| {
        sessions
            .iter()
            .filter(|session| of(session.state.observed(session.provider)))
            .count()
    };
    let counts = [
        (
            count(|state| state == Some(ActivityState::Working)),
            "working",
            "working",
        ),
        // Every kind of wait counts as waiting.
        (
            count(|state| state.is_some_and(ActivityState::waits_on_user)),
            "waiting",
            "waiting",
        ),
        (
            count(|state| state == Some(ActivityState::Idle)),
            "idle",
            "idle",
        ),
        (
            count(|state| state == Some(ActivityState::Unknown)),
            "running",
            "running",
        ),
        (count(|state| state.is_none()), "shell", "shells"),
    ]
    .into_iter()
    .filter(|(count, ..)| *count > 0)
    .map(|(count, one, many)| format!("{count} {}", if count == 1 { one } else { many }))
    .collect::<Vec<_>>();
    if counts.is_empty() {
        "-".into()
    } else {
        counts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::work::{
        Activity, ActivitySource, Checks, Comparison, Dirty, Head, LinearTicket, PullRequest,
        Session, TicketSource, Worktree,
    };

    const NOW: u64 = 1_800_000_000_000;

    fn item() -> Item {
        Item {
            project: "/repo/.git".into(),
            project_name: "repo".into(),
            key: ItemKey::Branch("fix/main-12-login".into()),
            branch: Some("fix/main-12-login".into()),
            worktree: Some(Worktree {
                path: "/repo/.worktrees/login".into(),
                primary: false,
                locked: false,
                created_at_unix_ms: None,
            }),
            head: None,
            comparison: Some(Comparison {
                base: "origin/main".into(),
                ahead: 3,
                behind: 1,
            }),
            dirty: Some(Dirty {
                paths: 4,
                conflicted: 1,
                newest_modified_at_unix_ms: Some(NOW - 60_000),
            }),
            pull_request: Some(PullRequest {
                number: 42,
                title: "Fix login".into(),
                url: "https://github.com/me/repo/pull/42".into(),
                state: PullRequestState::Open,
                draft: false,
                head_oid: "a".into(),
                contains_local_head: true,
                checks: Some(Checks {
                    passed: 3,
                    failed: 1,
                    pending: 0,
                    ..Default::default()
                }),
                review: Some(Review::Approved),
                updated_at: "2026-10-01T00:00:00Z".into(),
                read: None,
            }),
            linear: Some(LinearTicket {
                identifier: Some("MAIN-12".into()),
                title: None,
                url: None,
                source: TicketSource::BranchName,
            }),
            sessions: vec![Session {
                id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                provider: Some(cagents::agent::Provider::Claude),
                title: None,
                state: cagents::agent::ActivityState::Working,
            }],
            last_activity: Some(Activity {
                at_unix_ms: NOW - 60_000,
                source: ActivitySource::Files,
            }),
            error: None,
            column: Column::Active,
            derived: Column::Active,
            pinned: true,
            head_comparison: None,
        }
    }

    fn project(name: &str) -> cagents::work::Project {
        cagents::work::Project {
            repository: format!("/{name}/.git").into(),
            name: name.into(),
            root: Some(format!("/{name}").into()),
            base: Some("origin/main".into()),
            scanned_at_unix_ms: Some(NOW),
            scan_error: None,
            forge: Forge::NotGitHub,
        }
    }

    fn board(projects: Vec<cagents::work::Project>, items: Vec<Item>) -> Board {
        Board {
            generated_at_unix_ms: NOW,
            stale_after_days: 7,
            projects,
            items,
            linear_unavailable: None,
        }
    }

    fn card(branch: &str, column: Column) -> Item {
        let mut item = item();
        item.key = ItemKey::Branch(branch.into());
        item.branch = Some(branch.into());
        item.column = column;
        item.pinned = false;
        item.linear = None;
        item.worktree = None;
        item
    }

    fn listing(limit: usize, placed: bool) -> Listing<'static> {
        Listing {
            column: None,
            limit,
            program: "cagents",
            project: None,
            all: false,
            placed,
            current: None,
        }
    }

    #[test]
    fn card_json_states_each_fact_once() {
        let mut card = item();
        card.head = Some(Head {
            oid: "0123456789abcdef0123456789abcdef01234567".into(),
            committed_at_unix_ms: Some(NOW),
        });
        assert_eq!(
            card_json(&card, Some("origin/main"), Detail::Sparse),
            json!({
                "card": "fix/main-12-login",
                "project": "repo",
                "column": "active",
                "pinned": true,
                "worktree": "/repo/.worktrees/login",
                "head": "0123456789ab",
                "ahead": 3,
                "behind": 1,
                "changed_paths": 4,
                "conflicted_paths": 1,
                "pull_request": {
                    "number": 42,
                    "title": "Fix login",
                    "checks": "failing",
                    "review": "approved",
                },
                "ticket": {"identifier": "MAIN-12"},
                "sessions": [{"id": "00000000-0000-4000-8000-000000000001", "state": "working"}],
                "active_at": (NOW - 60_000) / 1000,
            })
        );
        // Selected, it states each field, even the ones that repeat.
        let complete = card_json(&card, Some("origin/main"), Detail::Complete);
        assert_eq!(complete["branch"], "fix/main-12-login");
        assert_eq!(complete["base"], "origin/main");
        assert_eq!(complete["primary"], false);
        assert_eq!(complete["pull_request"]["state"], "open");
        // Open, what Git has not answered is not claimed either way.
        assert_eq!(complete["pull_request"]["unpushed"], Value::Null);
        assert_eq!(complete["pull_request"]["unpulled"], Value::Null);
        let mut moved = card.clone();
        moved.head_comparison = Some(cagents::work::HeadComparison {
            unpushed: Some(true),
            unpulled: Some(true),
        });
        let moved = card_json(&moved, Some("origin/main"), Detail::Sparse);
        assert_eq!(moved["pull_request"]["unpushed"], true);
        assert_eq!(moved["pull_request"]["unpulled"], true);
        assert_eq!(complete["error"], Value::Null);
        // A card named by its worktree names its branch too, and a base
        // other than the project's is given.
        card.key = ItemKey::Worktree("/repo/.worktrees/login".into());
        card.pull_request.as_mut().unwrap().contains_local_head = false;
        card.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
        let value = card_json(&card, Some("origin/trunk"), Detail::Sparse);
        assert_eq!(value["card"], "/repo/.worktrees/login");
        assert_eq!(value["branch"], "fix/main-12-login");
        assert_eq!(value["base"], "origin/main");
        assert_eq!(value["pull_request"]["state"], "merged");
        assert_eq!(value["pull_request"]["unpushed"], true);
    }

    #[test]
    fn rows_name_every_fact_a_card_carries() {
        assert_eq!(
            row(&item(), Some(Path::new("/repo")), NOW),
            [
                "fix/main-12-login (pinned)".to_owned(),
                "repo".into(),
                "1 min ago".into(),
                "+3 -1".into(),
                "4 (1 conflicted)".into(),
                "#42 open, checks fail, approved".into(),
                "MAIN-12".into(),
                "1 working".into(),
                ".worktrees/login".into(),
            ]
        );
        // Across projects, a worktree keeps its whole path.
        assert_eq!(row(&item(), None, NOW)[8], "/repo/.worktrees/login");
        // A detached worktree is named by that path, in its own cell.
        let mut detached = item();
        detached.key = ItemKey::Worktree("/repo/.worktrees/login".into());
        detached.pinned = false;
        let cells = row(&detached, Some(Path::new("/repo")), NOW);
        assert_eq!([&cells[0], &cells[8]], ["(detached)", ".worktrees/login"]);
    }

    #[test]
    fn a_cards_sessions_are_counted_busiest_first() {
        use cagents::agent::ActivityState::{Idle, Unknown, Waiting, Working};
        let session = |state| Session {
            id: cagents::model::TerminalId::new(),
            provider: Some(cagents::agent::Provider::Claude),
            title: None,
            state,
        };
        assert_eq!(sessions(&[]), "-");
        assert_eq!(
            sessions(&[
                session(Idle),
                session(Working),
                session(Idle),
                session(Unknown),
                session(Waiting),
                session(Working),
            ]),
            "2 working, 1 waiting, 2 idle, 1 running"
        );
    }

    /// #5706: a terminal with no observed agent has no state, so a card
    /// counts it as a shell rather than as a session running unseen.
    #[test]
    fn a_cards_shells_are_counted_apart_from_its_agents() {
        use cagents::agent::ActivityState::{Unknown, Working};
        let session = |provider, state| Session {
            id: cagents::model::TerminalId::new(),
            provider,
            title: None,
            state,
        };
        let shell = || session(None, Unknown);
        let claude = Some(cagents::agent::Provider::Claude);
        assert_eq!(sessions(&[shell()]), "1 shell");
        assert_eq!(
            sessions(&[
                shell(),
                session(claude, Working),
                shell(),
                session(claude, Unknown)
            ]),
            "1 working, 1 running, 2 shells"
        );
        let mut card = item();
        card.sessions = vec![shell(), session(claude, Unknown)];
        let [shell, agent] = [0, 1].map(|index| card.sessions[index].id);
        assert_eq!(
            card_json(&card, None, Detail::Sparse)["sessions"],
            json!([{"id": shell}, {"id": agent, "state": "unknown"}])
        );
        assert_eq!(
            card_json(&card, None, Detail::Complete)["sessions"],
            json!([{"id": shell, "state": null}, {"id": agent, "state": "unknown"}])
        );
    }

    #[test]
    fn boards_group_by_column_and_report_what_could_not_be_read() {
        let mut stale = item();
        stale.column = Column::Stale;
        stale.key = ItemKey::Branch("old".into());
        stale.branch = Some("old".into());
        let mut repo = project("repo");
        repo.forge = Forge::Unavailable {
            reason: "gh is not\ninstalled".into(),
        };
        let mut board = board(vec![repo], vec![item(), stale]);
        board.linear_unavailable = Some("Add a Linear key".into());
        let human = board_human(&board, &listing(DEFAULT_LIMIT, false), NOW);
        let active = human.find("ACTIVE (1)").unwrap();
        let stale = human.find("STALE (1)").unwrap();
        assert!(active < stale);
        assert!(
            human.ends_with(
                "repo: GitHub is unavailable: gh is not installed\n\
                 Linear tickets could not be looked up: Add a Linear key\n\
                 (project repo at /repo)"
            ),
            "{human}"
        );
        let empty = Board {
            items: Vec::new(),
            projects: Vec::new(),
            linear_unavailable: None,
            ..board
        };
        assert_eq!(
            board_human(&empty, &listing(DEFAULT_LIMIT, false), NOW),
            "No cards"
        );
        let landed = Listing {
            column: Some(Column::Landed),
            ..listing(DEFAULT_LIMIT, false)
        };
        assert_eq!(board_human(&empty, &landed, NOW), "No cards in Landed");
        // An empty board of one project says which.
        let scoped = Board {
            projects: vec![project("repo")],
            ..empty
        };
        assert_eq!(
            board_human(&scoped, &listing(DEFAULT_LIMIT, true), NOW),
            "No cards in project repo\nhint: `cagents work --all` lists every project"
        );
    }

    #[test]
    fn one_projects_board_names_it_once_and_drops_columns_no_card_has() {
        let single = board(vec![project("repo")], vec![card("a", Column::Active)]);
        let human = board_human(&single, &listing(DEFAULT_LIMIT, true), NOW);
        let header = human.lines().nth(1).unwrap();
        assert_eq!(
            header.split_whitespace().collect::<Vec<_>>(),
            [
                "CARD", "ACTIVITY", "BASE", "CHANGES", "PULL", "REQUEST", "SESSIONS"
            ],
            "{human}"
        );
        assert!(
            human.ends_with(
                "\n(project repo at /repo)\nhint: `cagents work --all` lists every project"
            ),
            "{human}"
        );

        let mut other = card("b", Column::Stale);
        other.project = "/other/.git".into();
        other.project_name = "other".into();
        let both = board(
            vec![project("repo"), project("other")],
            vec![card("a", Column::Active), other],
        );
        let mut both = both;
        both.items[0].worktree = item().worktree;
        let human = board_human(&both, &listing(DEFAULT_LIMIT, false), NOW);
        // Every section keeps the same columns, so they read as one table.
        let headers: Vec<&str> = human
            .lines()
            .filter(|line| line.starts_with("CARD"))
            .collect();
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0], headers[1]);
        assert!(headers[0].contains("PROJECT"), "{human}");
        // With no one root to be relative to, a worktree is shown in full.
        assert!(human.contains(" /repo/.worktrees/login\n"), "{human}");
        assert!(!human.contains("(project"), "{human}");
        assert!(!human.contains("hint:"), "{human}");

        // A listing of every project names the card's project to remove it.
        both.items[1].column = Column::Landed;
        let all = Listing {
            all: true,
            ..listing(DEFAULT_LIMIT, false)
        };
        assert!(
            board_human(&both, &all, NOW).ends_with(
                "hint: `cagents work rm CARD --project PROJECT --dry-run` \
                 shows what removing a landed worktree loses"
            ),
            "{human}"
        );
    }

    #[test]
    fn a_listing_shows_the_newest_cards_of_each_column_and_how_to_see_the_rest() {
        let items = (0..12)
            .map(|index| card(&format!("work-{index}"), Column::InProgress))
            .chain([card("done", Column::Landed)])
            .collect();
        let board = board(vec![project("repo")], items);
        let human = board_human(&board, &listing(DEFAULT_LIMIT, true), NOW);
        assert!(human.contains("IN PROGRESS (10 of 12)\n"), "{human}");
        assert!(human.contains("\nwork-9 "), "{human}");
        assert!(!human.contains("work-10"), "{human}");
        assert!(human.contains("LANDED (1)\n"), "{human}");
        assert!(
            human.ends_with(
                "hint: `cagents work --column in-progress --limit 0` lists the rest; \
                 `cagents work --all` lists every project; \
                 `cagents work rm CARD --dry-run` shows what removing a landed worktree loses"
            ),
            "{human}"
        );

        let all = board_human(&board, &listing(0, false), NOW);
        assert!(all.contains("IN PROGRESS (12)\n"), "{all}");
        assert!(all.contains("work-11"), "{all}");

        let cards = listing(2, false).select(&board.items);
        assert_eq!(
            cards
                .visible
                .into_iter()
                .map(Item::label)
                .collect::<Vec<_>>(),
            ["work-0", "work-1", "done"]
        );
        assert_eq!(cards.omitted, [(Column::InProgress, 10)].into());
        let all_cards = listing(0, false).select(&board.items);
        assert_eq!(all_cards.visible.len(), board.items.len());
        assert!(all_cards.omitted.is_empty());
    }

    /// The card of the worktree this shell is in is listed however old, so
    /// an agent always finds its own branch.
    #[test]
    fn a_listing_keeps_the_card_of_the_current_worktree() {
        let mut items: Vec<Item> = (0..12)
            .map(|index| {
                let mut card = card(&format!("work-{index}"), Column::InProgress);
                card.worktree = Some(Worktree {
                    path: format!("/repo/.worktrees/{index}").into(),
                    primary: false,
                    locked: false,
                    created_at_unix_ms: None,
                });
                card
            })
            .collect();
        let mut primary = card("main", Column::InProgress);
        primary.worktree = Some(Worktree {
            path: "/repo".into(),
            primary: true,
            locked: false,
            created_at_unix_ms: None,
        });
        items.insert(3, primary);
        let board = board(vec![project("repo")], items);
        // The innermost worktree holding the directory is the current one,
        // not the primary checkout the linked worktrees sit inside.
        let current = current_worktree(&board.items, Path::new("/repo/.worktrees/11/src"));
        assert_eq!(current.as_deref(), Some(Path::new("/repo/.worktrees/11")));
        let inside = Listing {
            current: current.as_deref(),
            ..listing(DEFAULT_LIMIT, true)
        };
        let human = board_human(&board, &inside, NOW);
        assert!(human.contains("IN PROGRESS (11 of 13)\n"), "{human}");
        assert!(human.contains("\nwork-11 "), "{human}");
        assert!(!human.contains("work-10 "), "{human}");
        let limited = Listing { limit: 3, ..inside }.select(&board.items);
        assert_eq!(
            limited
                .visible
                .into_iter()
                .map(Item::label)
                .collect::<Vec<_>>(),
            ["work-0", "work-1", "work-2", "work-11"]
        );
    }

    #[test]
    fn work_listing_formats_agree_on_interleaved_cards_and_omissions() {
        let mut skipped = card("active-older", Column::Active);
        skipped.error = Some("git index unreadable".into());
        let current_path = Path::new("/repo/.worktrees/current");
        let mut current = card("review-current", Column::InReview);
        current.worktree = Some(Worktree {
            path: current_path.into(),
            primary: false,
            locked: false,
            created_at_unix_ms: None,
        });
        let board = board(
            vec![project("repo")],
            vec![
                card("review-new", Column::InReview),
                card("active-new", Column::Active),
                skipped,
                card("review-older", Column::InReview),
                current,
            ],
        );
        let listing = Listing {
            current: Some(current_path),
            ..listing(1, false)
        };
        let cards = listing.select(&board.items);
        let json = board_json(&board, &Scope::All, &cards, &["card".into()]);
        assert_eq!(
            json,
            json!({
                "cards": [
                    {"card": "review-new"},
                    {"card": "active-new"},
                    {"card": "review-current"},
                ],
                "omitted": {"active": 1, "in_review": 1},
            }),
        );

        let human = board_human(&board, &listing, NOW);
        let visible: Vec<_> = human
            .lines()
            .filter_map(|line| line.split_once(' ').map(|(first, _)| first))
            .filter(|first| matches!(*first, "active-new" | "review-new" | "review-current"))
            .collect();
        assert_eq!(visible, ["active-new", "review-new", "review-current"]);
        assert!(human.contains("ACTIVE (1 of 2)\n"), "{human}");
        assert!(human.contains("IN REVIEW (2 of 3)\n"), "{human}");
        assert!(!human.contains("\nreview-older "), "{human}");
        assert!(!human.contains("\nactive-older "), "{human}");
        assert!(
            human.contains("active-older: its changes could not be read: git index unreadable"),
            "{human}"
        );
        assert!(
            human.contains("cagents work --column COLUMN --limit 0"),
            "{human}"
        );
    }

    /// The listing's own options carry into its hints: the device, the
    /// project and the column.
    #[test]
    fn hints_extend_the_command_that_listed_the_board() {
        let items = (0..12)
            .map(|index| card(&format!("work-{index}"), Column::InProgress))
            .chain([card("done", Column::Landed)])
            .collect();
        let board = board(vec![project("repo")], items);
        let named = Listing {
            program: "cagents --device fw16",
            project: Some("'my repo'"),
            column: Some(Column::InProgress),
            ..listing(DEFAULT_LIMIT, false)
        };
        let mut filtered = board.clone();
        filtered
            .items
            .retain(|item| item.column == Column::InProgress);
        assert!(board_human(&filtered, &named, NOW).ends_with(
            "hint: `cagents --device fw16 work --project 'my repo' --column in-progress --limit 0` \
                 lists the rest"
        ));
        let named = Listing {
            column: None,
            ..named
        };
        assert!(board_human(&board, &named, NOW).ends_with(
            "`cagents --device fw16 work rm CARD --project 'my repo' --dry-run` \
                 shows what removing a landed worktree loses"
        ));
    }

    /// The current directory is placed as the daemon places a session's: a
    /// checkout or linked worktree belongs to its open repository; an open
    /// folder, or no open project, widens to every project.
    #[test]
    fn the_current_directory_selects_the_open_git_project_containing_it() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let repository = root.join("app/.git");
        std::fs::create_dir_all(repository.join("worktrees/linked")).unwrap();
        std::fs::write(repository.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(root.join("app/src")).unwrap();
        let linked = root.join("linked");
        std::fs::create_dir_all(linked.join("src")).unwrap();
        std::fs::write(
            linked.join(".git"),
            format!(
                "gitdir: {}\n",
                repository.join("worktrees/linked").display()
            ),
        )
        .unwrap();
        std::fs::write(repository.join("worktrees/linked/commondir"), "../..\n").unwrap();
        let folder = root.join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let open = |repository: &Path, kind| cagents::workspace_model::ModelProject {
            repository: repository.to_owned(),
            name: "fixture".into(),
            kind,
            ordinal: 0,
        };
        let projects = [
            open(&repository, cagents::model::ProjectKind::Git),
            open(&folder, cagents::model::ProjectKind::Folder),
        ];
        assert_eq!(
            containing(&root.join("app/src"), &projects),
            Some(repository.clone())
        );
        assert_eq!(containing(&linked.join("src"), &projects), Some(repository));
        assert_eq!(containing(&folder, &projects), None);
        assert_eq!(containing(&root, &projects), None);
    }

    #[test]
    fn work_alone_lists_and_takes_the_list_options() {
        let parse = |arguments: &[&str]| {
            Cli::try_parse_from(std::iter::once("cagents").chain(arguments.iter().copied()))
                .and_then(Cli::validated)
        };
        let Ok(Cli {
            command:
                TopCommand::Work {
                    command: None,
                    list,
                },
            ..
        }) = parse(&["work", "--column", "in-review", "--limit", "3"])
        else {
            panic!("`cagents work` alone should list");
        };
        assert_eq!(list.column, Some(Column::InReview));
        assert_eq!(list.limit, Some(3));
        assert!(matches!(
            parse(&["work", "ls", "--all"]),
            Ok(Cli {
                command: TopCommand::Work {
                    command: Some(WorkCommand::List(WorkListArgs { all: true, .. })),
                    ..
                },
                ..
            })
        ));
        assert!(parse(&["work", "--all", "rm", "x"]).is_err());
        // Global options still combine with a subcommand.
        assert!(matches!(
            parse(&["work", "--json", "rm", "x", "--dry-run"]),
            Ok(Cli {
                global: GlobalOptions { json: true, .. },
                command: TopCommand::Work {
                    command: Some(WorkCommand::Rm(_)),
                    ..
                },
                ..
            })
        ));
        assert!(parse(&["work", "--all", "--project", "x"]).is_err());
    }

    /// A detached card is named by the path a listing shows, which a
    /// quoted `~` must not break.
    #[test]
    fn a_card_named_by_a_home_relative_path_is_sent_whole() {
        let home = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(home.path()).unwrap();
        std::fs::create_dir_all(home.join("linked")).unwrap();
        std::fs::write(home.join("linked/.git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(
            item_in("~/linked".into(), Some(&home), true),
            home.join("linked").to_string_lossy()
        );
        // A branch, or a path only the daemon can place, is sent as given.
        assert_eq!(item_in("fix/login".into(), Some(&home), true), "fix/login");
        assert_eq!(item_in("~/absent".into(), Some(&home), true), "~/absent");
        std::fs::create_dir_all(home.join("placeholder/.git")).unwrap();
        assert_eq!(
            item_in("~/placeholder".into(), Some(&home), true),
            "~/placeholder"
        );
        assert_eq!(
            item_in(".worktrees/linked".into(), Some(&home), true),
            ".worktrees/linked"
        );
    }

    #[test]
    fn remote_card_paths_are_expanded_without_opening_local_checkouts() {
        let fixture = tempfile::tempdir().unwrap();
        let checkout = fixture.path().join("checkout");
        let alias = fixture.path().join("alias");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::write(checkout.join(".git"), "gitdir: elsewhere\n").unwrap();
        std::os::unix::fs::symlink(&checkout, &alias).unwrap();

        let target = alias.to_str().unwrap();
        assert_eq!(item_in(target.into(), None, false), target);
        assert_eq!(
            item_in("~/alias".into(), Some(fixture.path()), false),
            target
        );
        assert_eq!(
            item_in("~//alias".into(), Some(fixture.path()), false),
            target
        );
        assert_eq!(
            item_in(target.into(), None, true),
            checkout.canonicalize().unwrap().to_str().unwrap()
        );
        assert_eq!(item_in("fix/login".into(), None, false), "fix/login");
    }

    #[test]
    fn non_utf8_card_json_preserves_the_action_identifier_and_escaped_label() {
        let mut invalid = card(r"legacy-\xFF", Column::InProgress);
        invalid.key = ItemKey::Branch(":6c65676163792dff".into());
        let literal = card("legacy-\u{fffd}", Column::InProgress);
        let raw = card_json(&invalid, None, Detail::Sparse);
        let text = card_json(&literal, None, Detail::Sparse);
        assert_eq!(raw["card"], "branch::6c65676163792dff");
        assert_eq!(raw["branch"], r"legacy-\xFF");
        assert_ne!(raw["card"], text["card"]);
        assert_ne!(raw["branch"], text["branch"]);
        assert_eq!(row(&invalid, None, 0)[0], r"legacy-\xFF");
    }

    /// #7377: a project with many snapshots lists a page of them, newest
    /// first, each on one line, and says how to list the rest; scripts still
    /// get them all unless they ask for fewer.
    #[test]
    fn many_snapshots_list_in_a_bounded_page() {
        let snapshots: Vec<SavedSnapshot> = (0..60u64)
            .map(|index| SavedSnapshot {
                project: "/home/person/notes/.git".into(),
                project_name: "notes".into(),
                refname: format!("stash@{{{index}}}"),
                oid: "0123456789ab".into(),
                created_at_unix_ms: Some(1_800_000_000_000 - index * 60_000),
                subject: format!(
                    "WIP on fix/{index}: 0123456789ab a commit message that goes on and on \
                     about what it changed and why it had to"
                ),
                worktree: Some(format!("/home/person/notes/.worktrees/fix-{index}").into()),
            })
            .collect();
        let output = snapshots_output(
            snapshots.clone(),
            None,
            "cagents work snapshots --project notes",
            1_800_000_000_000,
        );
        let lines: Vec<&str> = output.human.lines().collect();
        assert_eq!(lines.len(), 1 + 20 + 2, "{}", output.human);
        assert!(lines[1].starts_with("stash@{0} "), "{}", output.human);
        assert!(
            lines
                .iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(*line) <= 120
                    || line.starts_with("hint: "))
        );
        assert_eq!(lines[21], "+40 more snapshots");
        assert_eq!(
            lines[22],
            "hint: `cagents work snapshots --project notes --limit 0` lists them all"
        );
        assert_eq!(output.data["snapshots"].as_array().unwrap().len(), 60);
        assert_eq!(output.data["snapshots"][59]["refname"], "stash@{59}");
        assert!(output.data.get("omitted").is_none());

        let output = snapshots_output(snapshots, Some(5), "cagents work snapshots", 0);
        assert_eq!(output.data["snapshots"].as_array().unwrap().len(), 5);
        assert_eq!(output.data["snapshots"][0]["refname"], "stash@{0}");
        assert_eq!(output.data["omitted"], 55);
    }

    fn init_setup_repo(root: &Path) -> (PathBuf, PathBuf) {
        let primary = root.join("repo");
        std::fs::create_dir_all(&primary).unwrap();
        let run_git = |cwd: &Path, args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run_git(&primary, &["init", "-b", "main"]);
        run_git(&primary, &["config", "user.name", "Test"]);
        run_git(&primary, &["config", "user.email", "test@example.com"]);
        std::fs::write(primary.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(primary.join("README.md"), "hello\n").unwrap();
        run_git(&primary, &["add", ".gitignore", "README.md"]);
        run_git(&primary, &["commit", "-m", "initial"]);
        let linked = root.join("linked");
        run_git(
            &primary,
            &[
                "worktree",
                "add",
                "-b",
                "feat/setup",
                linked.to_str().unwrap(),
            ],
        );
        (primary, linked)
    }

    fn local_user_context() -> ServiceRequestContext {
        ServiceRequestContext {
            authority: Authority::default(),
        }
    }

    fn hosted_agent_context() -> ServiceRequestContext {
        ServiceRequestContext {
            authority: Authority::session("test-token".into()),
        }
    }

    #[test]
    fn work_setup_cli_shows_trusts_and_prepares_worktree_config() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(tmp.path()).unwrap();
        let (primary, linked) = init_setup_repo(&canonical_root);
        let user = local_user_context();
        let hosted = hosted_agent_context();

        // Without .cagents/worktree.toml, show reports configured = false.
        let empty = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Show {
                    project: Some(linked.clone()),
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(empty.data["configured"], false);

        // Add a config with both copy pattern and setup command.
        std::fs::create_dir_all(primary.join(".cagents")).unwrap();
        std::fs::write(
            primary.join(".cagents/worktree.toml"),
            "copy = [\".env\"]\nsetup = \"echo ready\"\n",
        )
        .unwrap();
        std::fs::write(primary.join(".env"), "SECRET=1\n").unwrap();

        let shown = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Show {
                    project: Some(linked.clone()),
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(shown.data["configured"], true);
        assert_eq!(shown.data["requires_trust"], true);
        assert_eq!(shown.data["trusted"], false);
        let fingerprint = shown.data["plan"]["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned();

        // Prepare is refused before trust.
        let untrusted = match execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Prepare {
                    worktree: linked.clone(),
                    project: None,
                    skip: false,
                },
            },
            &user,
        ) {
            Err(error) => error,
            Ok(_) => panic!("prepare must fail before trust"),
        };
        assert_eq!(untrusted.kind, "work_setup_trust_required");

        // Hosted agent sessions cannot grant trust.
        let agent_trust = match execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Trust {
                    project: Some(primary.clone()),
                    fingerprint: Some(fingerprint.clone()),
                },
            },
            &hosted,
        ) {
            Err(error) => error,
            Ok(_) => panic!("hosted agent must not grant worktree setup trust"),
        };
        assert_eq!(agent_trust.kind, "work_setup_user_only");

        // Mismatched fingerprint is refused.
        let wrong_fp = match execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Trust {
                    project: Some(primary.clone()),
                    fingerprint: Some("0000".into()),
                },
            },
            &user,
        ) {
            Err(error) => error,
            Ok(_) => panic!("fingerprint mismatch must be refused"),
        };
        assert_eq!(wrong_fp.kind, "work_setup_config_changed");

        // Explicit user trust with exact fingerprint succeeds.
        let trusted = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Trust {
                    project: Some(linked.clone()),
                    fingerprint: Some(fingerprint.clone()),
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(trusted.data["trusted"], true);

        // Prepare now copies `.env` and returns the prepared command without executing it.
        let prepared = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Prepare {
                    worktree: linked.clone(),
                    project: None,
                    skip: false,
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(prepared.data["configured"], true);
        assert_eq!(prepared.data["prepared"]["skipped"], false);
        assert_eq!(
            std::fs::read_to_string(linked.join(".env")).unwrap(),
            "SECRET=1\n"
        );
        assert!(
            prepared.data["prepared"]["command"]
                .as_str()
                .unwrap()
                .contains("echo ready")
        );

        // --skip short-circuits cleanly.
        let skipped = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Prepare {
                    worktree: linked,
                    project: None,
                    skip: true,
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(skipped.data["prepared"]["skipped"], true);
    }

    #[test]
    fn work_setup_run_enforces_trust_executes_recipe_and_preserves_worktree_on_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(tmp.path()).unwrap();
        let (primary, linked) = init_setup_repo(&canonical_root);
        let user = local_user_context();

        std::fs::create_dir_all(primary.join(".cagents")).unwrap();
        std::fs::write(
            primary.join(".cagents/worktree.toml"),
            "copy = [\".env\"]\nsetup = [\"printf '%s' ok > setup-ran.txt\", \"echo ran-ok\"]\n",
        )
        .unwrap();
        std::fs::write(primary.join(".env"), "TOKEN=abc\n").unwrap();

        // Untrusted run must be refused without executing commands.
        let untrusted = match execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Run {
                    worktree: linked.clone(),
                    project: None,
                    skip: false,
                },
            },
            &user,
        ) {
            Err(error) => error,
            Ok(_) => panic!("run must refuse untrusted setup"),
        };
        assert_eq!(untrusted.kind, "work_setup_trust_required");
        assert!(!linked.join("setup-ran.txt").exists());

        // --skip short-circuits even before execution.
        let skipped = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Run {
                    worktree: linked.clone(),
                    project: None,
                    skip: true,
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(skipped.data["executed"], false);
        assert_eq!(skipped.data["prepared"]["skipped"], true);

        // Trust and run end-to-end.
        execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Trust {
                    project: Some(primary.clone()),
                    fingerprint: None,
                },
            },
            &user,
        )
        .unwrap();

        let ran = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Run {
                    worktree: linked.clone(),
                    project: None,
                    skip: false,
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(ran.data["executed"], true);
        assert_eq!(ran.data["exit_code"], 0);
        assert_eq!(
            std::fs::read_to_string(linked.join(".env")).unwrap(),
            "TOKEN=abc\n"
        );
        assert_eq!(
            std::fs::read_to_string(linked.join("setup-ran.txt")).unwrap(),
            "ok"
        );
        assert!(ran.data["stdout"].as_str().unwrap().contains("ran-ok"));

        // A failing command returns work_setup_failed and preserves the worktree and copies.
        std::fs::write(
            primary.join(".cagents/worktree.toml"),
            "copy = [\".env\"]\nsetup = \"echo boom >&2; exit 7\"\n",
        )
        .unwrap();
        execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Trust {
                    project: Some(primary.clone()),
                    fingerprint: None,
                },
            },
            &user,
        )
        .unwrap();
        let failed = match execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Run {
                    worktree: linked.clone(),
                    project: None,
                    skip: false,
                },
            },
            &user,
        ) {
            Err(error) => error,
            Ok(_) => panic!("failing setup command must return error"),
        };
        assert_eq!(failed.kind, "work_setup_failed");
        assert!(failed.message.contains("boom"));
        assert!(linked.join(".env").exists());

        // Untrust revokes recorded trust, is idempotent, and blocks subsequent runs.
        let scoped = hosted_agent_context();
        let scoped_err = match execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Untrust {
                    project: Some(primary.clone()),
                },
            },
            &scoped,
        ) {
            Err(error) => error,
            Ok(_) => panic!("hosted session must not untrust worktree setup"),
        };
        assert_eq!(scoped_err.kind, "work_setup_user_only");

        let revoked = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Untrust {
                    project: Some(primary.clone()),
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(revoked.command, "work.setup.untrust");
        assert_eq!(revoked.data["revoked"], json!(true));
        assert_eq!(revoked.data["trusted"], json!(false));

        let again = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Untrust {
                    project: Some(primary.clone()),
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(again.data["revoked"], json!(false));

        let shown = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Show {
                    project: Some(primary),
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(shown.data["trusted"], json!(false));
    }
}
