//! `cagents work`: the daemon's board of every worktree and branch in
//! progress, newest activity first.
mod comments;

use super::fields::{Detail, Row, seconds, word};
use super::*;
use cagents::agent_execution::directory::Shown;
use cagents::control::grammar::work::*;
use cagents::work::{
    Board, CheckOutcome, Column, Forge, Item, ItemKey, Keep, PullRequestState, Removal,
    RemovalBlocker, RemovalPlan, Removed, Request, Response, Review, SavedSnapshot, Scope,
    holders::{Contributor, Holders, SendBack},
};
use cagents::worktree_content::Verdict;
use cagents::worktree_setup::{TrustReply, TrustRequest};
use cagents_work_client::{self as work_client, BOARD_TIMEOUT, FRESH_BOARD_TIMEOUT};

mod holders;
mod show;
mod steward;
use holders::{holder_cell, holder_json};

/// How long a board may wait on its first scan or a fresh rescan, on top of
/// daemon's own minute.
const PLAN_TIMEOUT: Duration = Duration::from_secs(90);
/// Why a daemon that predates the answer doesn't say who holds a card.
fn holders_need_update() -> String {
    older_service("the running background service is older than this command.")
}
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

    /// [`Self::connect`] for a command that checks for long, or asks GitHub,
    /// before it changes anything. A caller that may change only its own
    /// sessions hears that from the daemon now rather than at the end.
    fn connect_to_change(context: &ServiceRequestContext) -> Result<Self, AppError> {
        let mut daemon = Self::connect(context, true)?;
        if context.scoped() {
            super::confirm_shared_reach(&mut daemon.client).map_err(protocol_error)?;
        }
        Ok(daemon)
    }

    /// The connection a removal's plan is read on. Confirmed with `--yes`, it
    /// is one the removal itself would be allowed on, though that asks on
    /// one of its own. For a single-card preview or `--dry-run`, a scoped
    /// caller still authenticates so the daemon attributes occupancy blockers
    /// the same way `--yes` does.
    fn connect_to_remove(
        arguments: &RemoveArgs,
        context: &ServiceRequestContext,
    ) -> Result<Self, AppError> {
        if arguments.yes {
            Self::connect_to_change(context)
        } else {
            let mut daemon = Self::connect(context, false)?;
            if !arguments.landed && context.scoped() {
                match daemon.client.authenticate(context.authority.clone()) {
                    Ok(()) | Err(ControlError::Remote { .. }) => {}
                    Err(error) => return Err(protocol_error(error)),
                }
            }
            Ok(daemon)
        }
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
        Ok(match self.here_scope()? {
            CurrentScope::Git(repository) => Some(repository),
            CurrentScope::Folder(_) | CurrentScope::OnlyFolders | CurrentScope::Unplaced => None,
        })
    }

    /// How the current directory relates to the daemon's open projects, placed
    /// as the daemon places a session's directory. A remote device's projects
    /// are not where this shell runs, so there it is always unplaced.
    fn here_scope(&mut self) -> Result<CurrentScope, AppError> {
        if cagents::device::is_remote() {
            return Ok(CurrentScope::Unplaced);
        }
        let Ok(directory) = std::env::current_dir() else {
            return Ok(CurrentScope::Unplaced);
        };
        let (_, projects) = self
            .client
            .read_workspace_projects()
            .map_err(protocol_error)?;
        Ok(classify_directory(&directory, &projects))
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

/// How the current directory relates to the daemon's open projects.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CurrentScope {
    /// Inside an open Git repository (identified by its repository key).
    Git(PathBuf),
    /// Inside an open plain folder (not a Git repository), or outside every
    /// open project when a single plain folder is the only open project.
    Folder(String),
    /// Outside every open project when every open project is a plain folder.
    OnlyFolders,
    /// Outside every open project, with at least one Git project or none open.
    Unplaced,
}

fn classify_directory(
    directory: &Path,
    projects: &[cagents::workspace_model::ModelProject],
) -> CurrentScope {
    if let Some(repository) = cagents::project_location::place_among(directory, projects).project
        && let Some(project) = projects
            .iter()
            .find(|project| project.repository == repository)
    {
        return match project.kind {
            cagents::model::ProjectKind::Git => CurrentScope::Git(repository),
            cagents::model::ProjectKind::Folder => CurrentScope::Folder(project.name.clone()),
        };
    }
    if !projects.is_empty()
        && projects
            .iter()
            .all(|project| project.kind == cagents::model::ProjectKind::Folder)
    {
        return match projects {
            [only] => CurrentScope::Folder(only.name.clone()),
            _ => CurrentScope::OnlyFolders,
        };
    }
    CurrentScope::Unplaced
}

/// The repository key of the open Git project `directory` is in. An open
/// folder has no worktrees, so it widens the listing like no project.
#[cfg(test)]
fn containing(
    directory: &Path,
    projects: &[cagents::workspace_model::ModelProject],
) -> Option<PathBuf> {
    match classify_directory(directory, projects) {
        CurrentScope::Git(repository) => Some(repository),
        CurrentScope::Folder(_) | CurrentScope::OnlyFolders | CurrentScope::Unplaced => None,
    }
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
        WorkCommand::Show {
            subject,
            project,
            limit,
        } => show::show(&subject, project, limit, context),
        WorkCommand::Pin {
            item,
            column,
            project,
        } => pin(item, Some(column), project, context),
        WorkCommand::Unpin { item, project } => pin(item, None, project, context),
        WorkCommand::Merge(arguments) => merge::merge(arguments, context),
        WorkCommand::Rm(arguments) if arguments.landed => landed::remove(arguments, context),
        WorkCommand::Rm(arguments) => remove(arguments, context),
        WorkCommand::Restore { snapshot, project } => restore::restore(&snapshot, project, context),
        WorkCommand::Snapshots { project, limit } => snapshots(project, limit, context),
        WorkCommand::Comments { command } => comments::execute(command, context),
        WorkCommand::Steward { command } => steward::execute(command, context),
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

fn too_old() -> AppError {
    AppError::new(
        "unsupported",
        "The running background service is older than this command. Restart cagents to update it",
    )
}

/// Has the daemon change a project's setup trust for an agent. It decides
/// whether this one may and records which one did, which this process can't be
/// taken at its word for.
fn trust_as_agent(
    request: &TrustRequest,
    context: &ServiceRequestContext,
) -> Result<TrustReply, AppError> {
    let request = request
        .encode()
        .map_err(|error| AppError::new("work_setup", error))?;
    let reply = Daemon::connect(context, true)?
        .client
        .worktree_creation(request, Duration::from_secs(45))
        .map_err(|error| match error {
            // A daemon that can only record trust says it doesn't know this.
            ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message,
                ..
            } if message.starts_with("unknown variant") => too_old(),
            error => protocol_error(error),
        })?
        .ok_or_else(too_old)?;
    TrustReply::decode(&reply).map_err(|error| AppError::new("work_setup", error))
}

fn unexpected_trust() -> AppError {
    AppError::new("work_setup", "Unexpected answer about worktree setup trust")
}

fn setup(
    command: WorkSetupCommand,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    setup_with(command, context, |request| trust_as_agent(request, context))
}

/// [`setup`], where `trust` changes the trust for an agent.
fn setup_with(
    command: WorkSetupCommand,
    context: &ServiceRequestContext,
    trust: impl FnOnce(&TrustRequest) -> Result<TrustReply, AppError>,
) -> Result<CommandOutput, AppError> {
    if cagents::device::is_remote() {
        return Err(AppError::new(
            "work_setup_local_only",
            "Worktree setup operates on worktrees on this computer; omit --device or use --device local",
        ));
    }
    let cancel = cagents::process::CancellationToken::new();
    match command {
        WorkSetupCommand::Init {
            project,
            force,
            dry_run,
        } => {
            let start = match project {
                Some(path) => path,
                None => std::env::current_dir()
                    .map_err(|error| AppError::new("work_setup", error.to_string()))?,
            };
            let primary = resolve_primary_checkout(&start)?;
            let template = cagents::worktree_setup::generate_template(&primary);
            let path = primary.join(".cagents/worktree.toml");
            if dry_run {
                let mut lines = vec![format!("Would write {}:", path.display())];
                if !template.detected.is_empty() {
                    lines.push(format!("Detected: {}", template.detected.join(", ")));
                }
                lines.push(String::new());
                lines.push(template.toml.trim_end().to_owned());
                return Ok(CommandOutput {
                    command: "work.setup.init",
                    data: json!({
                        "primary": primary,
                        "path": path,
                        "dry_run": true,
                        "written": false,
                        "detected": template.detected,
                        "copy": template.copy,
                        "setup": template.setup,
                        "content": template.toml,
                    }),
                    human: lines.join("\n"),
                });
            }
            let written_path = cagents::worktree_setup::write_template(&primary, &template, force)
                .map_err(setup_error)?;
            let mut lines = vec![format!("Wrote {}", written_path.display())];
            if !template.detected.is_empty() {
                lines.push(format!("Detected: {}", template.detected.join(", ")));
            }
            if !template.setup.is_empty() {
                lines.push(
                    "Review the file, then run `cagents work setup trust` to approve its setup commands."
                        .to_owned(),
                );
            } else {
                lines.push(
                    "Edit the file to add `copy` patterns or `setup` commands, then run `cagents work setup show`."
                        .to_owned(),
                );
            }
            Ok(CommandOutput {
                command: "work.setup.init",
                data: json!({
                    "primary": primary,
                    "path": written_path,
                    "dry_run": false,
                    "written": true,
                    "detected": template.detected,
                    "copy": template.copy,
                    "setup": template.setup,
                    "content": template.toml,
                }),
                human: lines.join("\n"),
            })
        }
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
                format!("Main checkout: {}", primary.display()),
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
            if context.hosted_agent() {
                let request = TrustRequest::Trust {
                    primary: primary.clone(),
                    plan: plan.clone(),
                };
                match trust(&request)? {
                    TrustReply::Trusted => {}
                    _ => return Err(unexpected_trust()),
                }
            } else {
                cagents::worktree_setup::trust(&primary, &plan, &cancel).map_err(setup_error)?;
            }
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
            let start = match project {
                Some(path) => path,
                None => std::env::current_dir()
                    .map_err(|error| AppError::new("work_setup", error.to_string()))?,
            };
            let primary = resolve_primary_checkout(&start)?;
            let revoked = if context.hosted_agent() {
                let request = TrustRequest::Untrust {
                    primary: primary.clone(),
                };
                match trust(&request)? {
                    TrustReply::Untrusted { revoked } => revoked,
                    _ => return Err(unexpected_trust()),
                }
            } else {
                cagents::worktree_setup::untrust(&primary, &cancel).map_err(setup_error)?
            };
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
                } else if prepared.trust_required {
                    lines.push(
                        "Setup commands aren't trusted. Review them with `cagents work setup show`, then approve them with `cagents work setup trust`."
                            .to_owned(),
                    );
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
            // Asked to run commands it may not, this copies nothing either.
            if !skip
                && !cagents::worktree_setup::is_trusted(&primary, &plan, &cancel)
                    .map_err(setup_error)?
            {
                return Err(setup_error(
                    cagents::worktree_setup::SetupError::TrustRequired,
                ));
            }
            let prepared =
                cagents::worktree_setup::prepare(&primary, &worktree, &plan, skip, &cancel)
                    .map_err(setup_error)?;
            // Trust was withdrawn while the files were copied.
            if prepared.trust_required {
                return Err(setup_error(
                    cagents::worktree_setup::SetupError::TrustRequired,
                ));
            }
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
            let output =
                run_setup_commands(recipe, &worktree, !human_output()).map_err(|error| {
                    AppError::new(
                        "work_setup_failed",
                        format!("Failed to launch worktree setup command: {error}"),
                    )
                })?;
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let exit_code = output.status.code();
            if !output.status.success() {
                return Err(setup_command_failed(
                    &worktree,
                    output.status,
                    &stdout,
                    &stderr,
                ));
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
                human: format!(
                    "Completed worktree setup in {} ({} copied, {} skipped, {} missing)",
                    worktree.display(),
                    prepared.copied.len(),
                    prepared.skipped_paths.len(),
                    prepared.missing_patterns.len()
                ),
            })
        }
    }
}

/// How many lines of each stream a failed setup command's message repeats.
const SETUP_FAILURE_LINES: usize = 20;

/// The end of what a setup command `said` on `stream`, under a heading.
fn last_lines(stream: &str, said: &str) -> Option<String> {
    let said = said.trim_end();
    if said.is_empty() {
        return None;
    }
    Some(
        match said.rmatch_indices('\n').nth(SETUP_FAILURE_LINES - 1) {
            Some((at, _)) => format!(
                "\n{stream}, its last {SETUP_FAILURE_LINES} lines:\n{}",
                &said[at + 1..]
            ),
            None => format!("\n{stream}:\n{said}"),
        },
    )
}

/// A setup command's failure, with what it said if that was captured.
fn setup_command_failed(
    worktree: &Path,
    status: std::process::ExitStatus,
    stdout: &str,
    stderr: &str,
) -> AppError {
    let mut message = format!(
        "Worktree setup command failed in {} ({status}); worktree and completed copies were kept",
        worktree.display(),
    );
    // Many tools report what went wrong on standard output.
    for (stream, said) in [("stdout", stdout), ("stderr", stderr)] {
        if let Some(said) = last_lines(stream, said) {
            message.push_str(&said);
        }
    }
    AppError {
        kind: "work_setup_failed",
        message,
        details: Some(json!({
            "exit_code": status.code(),
            "stdout": stdout,
            "stderr": stderr,
        })),
    }
}

enum PlanDecision {
    DryRun(CommandOutput),
    Proceed { keep: Keep, token: String },
}

#[derive(Serialize)]
struct PlanJson<'a> {
    #[serde(flatten)]
    plan: &'a RemovalPlan,
    #[serde(skip_serializing_if = "Option::is_none")]
    blocker: Option<&'a str>,
}

fn path_in_worktree(candidate: &Path, worktree: &Path) -> bool {
    if candidate.starts_with(worktree) {
        return true;
    }
    if !cagents::device::is_remote()
        && let Ok(canonical) = std::fs::canonicalize(candidate)
    {
        let worktree = std::fs::canonicalize(worktree).unwrap_or_else(|_| worktree.to_owned());
        return canonical.starts_with(worktree);
    }
    false
}

/// Whether the daemon's occupancy blocker only reports this CLI invocation
/// itself because the current shell is inside the worktree.
fn blocker_is_this_process(blocker: &str) -> bool {
    blocker.contains(&format!("(process {})", std::process::id()))
}

#[cfg(test)]
fn decide_removal(
    plan: &RemovalPlan,
    blocker: Option<&str>,
    arguments: &RemoveArgs,
    shell_directory: Option<&Path>,
) -> Result<PlanDecision, AppError> {
    decide_removal_for(plan, blocker, None, arguments, shell_directory)
}

fn decide_removal_for(
    plan: &RemovalPlan,
    blocker: Option<&str>,
    open_candidates: Option<&[String]>,
    arguments: &RemoveArgs,
    shell_directory: Option<&Path>,
) -> Result<PlanDecision, AppError> {
    let shell_inside =
        shell_directory.is_some_and(|directory| path_in_worktree(directory, &plan.inspection.path));
    let blocker = blocker
        .filter(|message| !(shell_inside && blocker_is_this_process(message)))
        .map(super::format::daemon_diagnostic);
    let described = plan_human(plan, open_candidates.unwrap_or_default());
    if arguments.dry_run {
        let mut human = described;
        if let Some(blocker) = &blocker {
            human.push_str(&format!("\nBlocked: {blocker}"));
        }
        if shell_inside {
            human.push_str("\nThis shell is inside the worktree; leave it before removing.");
        }
        let plan = PlanJson {
            plan,
            blocker: blocker.as_deref(),
        };
        return Ok(PlanDecision::DryRun(CommandOutput {
            command: "work.rm",
            data: json!({
                "plan": plan,
                "open_candidates": open_candidates,
                "removed": null,
            }),
            human,
        }));
    }
    let keep = if arguments.snapshot {
        Keep::Snapshot
    } else if arguments.discard {
        Keep::Discard
    } else {
        Keep::Nothing
    };
    if let Some(refusal) = refused_plan(plan, &described, keep, arguments.delete_branch) {
        return Err(AppError::new("work_removal_refused", refusal));
    }
    let token = match (arguments.token.as_deref(), plan.inspection.token.as_deref()) {
        (Some(expected), Some(current)) if expected != current => {
            return Err(AppError::new(
                "work_removal_changed",
                format!(
                    "{described}\n\nThe worktree changed since the plan with that token; review this plan and retry"
                ),
            ));
        }
        (_, Some(current)) => current.to_owned(),
        (_, None) => return Err(AppError::new("work_removal_refused", described)),
    };
    // This command's own working directory would refuse the removal.
    if shell_inside {
        return Err(AppError::new(
            "work_removal_refused",
            format!("{described}\n\nThis shell is inside the worktree; leave it and retry"),
        ));
    }
    if !arguments.yes {
        if let Some(blocker) = &blocker {
            return Err(AppError::new(
                "work_removal_refused",
                format!("{described}\n\n{blocker}"),
            ));
        }
        return Err(AppError::new(
            "work_removal_unconfirmed",
            format!("{described}\n\nPass --yes to remove it, or --dry-run to only see this plan"),
        ));
    }
    Ok(PlanDecision::Proceed { keep, token })
}

/// Runs the prepared setup `recipe` in `worktree`. Its output is the caller's
/// own, and so is a terminal's input, as in the app's setup terminal, unless
/// `captured` for `--json`, which prints one result at the end.
fn run_setup_commands(
    recipe: &str,
    worktree: &Path,
    captured: bool,
) -> std::io::Result<std::process::Output> {
    use std::{io::IsTerminal as _, process::Stdio};
    let mut command = std::process::Command::new("/bin/sh");
    command.arg("-c").arg(recipe).current_dir(worktree);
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
    if !captured {
        // An agent's shell can hold an open input that never says anything, and
        // a script's may be its own list: only somebody at a terminal answers.
        if std::io::stdin().is_terminal() {
            command.stdin(Stdio::inherit());
        }
        command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    }
    command.output()
}

fn remove(
    mut arguments: RemoveArgs,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut daemon = Daemon::connect_to_remove(&arguments, context)?;
    let named = arguments
        .project
        .as_ref()
        .map(|project| project.display().to_string());
    let scope = daemon.scope(arguments.project.take())?;
    let item = item_argument(
        arguments
            .item
            .take()
            .expect("clap requires one without --landed"),
    );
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
    // An older daemon that does not advertise `worktree.removal_blocker.v1`
    // returns `Ok(None)`; preview proceeds without a blocker and `--yes` still
    // refuses on the daemon.
    let blocker = if arguments.dry_run || !arguments.yes {
        daemon
            .client
            .removal_blocker(
                RemovalBlocker {
                    scope: scope.clone(),
                    item: item.clone(),
                },
                PLAN_TIMEOUT,
            )
            .map_err(protocol_error)?
            .flatten()
    } else {
        None
    };
    // Something to know, not to stop for, so a daemon that can't say leaves
    // it out.
    let open_candidates = daemon
        .client
        .open_candidates()
        .ok()
        .flatten()
        .map(|open| filed_from(open, &plan.inspection.path));
    // The removal, which reads the worktree again, asks on a connection of its own.
    drop(daemon);
    let (keep, token) = match decide_removal_for(
        &plan,
        blocker.as_deref(),
        open_candidates.as_deref(),
        &arguments,
        local_directory().as_deref(),
    )? {
        PlanDecision::DryRun(output) => return Ok(output),
        PlanDecision::Proceed { keep, token } => (keep, token),
    };
    let request = Request::Remove(Box::new(Removal {
        scope,
        item,
        token,
        keep,
        delete_branch: arguments.delete_branch,
    }));
    let Response::Removed(removed) =
        Daemon::connect(context, true)?.send_with(request, REMOVE_TIMEOUT, |error| {
            unanswered(error, named.as_deref())
        })?
    else {
        return Err(AppError::new("work", "Unexpected Work board response"));
    };
    Ok(CommandOutput {
        command: "work.rm",
        human: removed_human(&removed, &plan.inspection.verdict),
        data: json!({ "plan": plan, "open_candidates": open_candidates, "removed": removed }),
    })
}

/// `--project` as a hint appends it to a command: `=` before a value starting
/// with `-` so clap does not read a flag, shell-quoted when needed.
fn format_project(value: &str) -> String {
    let separator = if value.starts_with('-') { '=' } else { ' ' };
    format!(" --project{separator}{}", super::format::shell_word(value))
}

/// A removal's failed request. Without an answer it may still be running.
fn unanswered(error: ControlError, project: Option<&str>) -> AppError {
    match error {
        error if error.may_have_been_carried_out() => {
            let program = super::format::program();
            let project = project.map(format_project).unwrap_or_default();
            AppError::new(
                "work_removal_unanswered",
                format!(
                    "{}. The removal may still finish. Check `{program} work list{project}` and look for saved changes in `{program} work snapshots{project}`.",
                    error.told()
                ),
            )
        }
        error => protocol_error(error),
    }
}

fn snapshots(
    project: Option<PathBuf>,
    limit: Option<usize>,
    context: &ServiceRequestContext,
) -> Result<CommandOutput, AppError> {
    let mut daemon = Daemon::connect(context, false)?;
    let mut again = format!("{} work snapshots", super::format::program());
    if let Some(project) = &project {
        again.push_str(&format_project(&project.display().to_string()));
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
        super::budget::line_width(),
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
    width: usize,
    now_ms: u64,
) -> CommandOutput {
    let shown = super::budget::rows(limit).min(snapshots.len());
    let omitted = snapshots.len() - shown;
    let mut human = snapshots_human(&snapshots[..shown], width, now_ms);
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

/// The titles of the candidates in `open` that were filed from `worktree`.
fn filed_from(open: Vec<cagents::candidates::Candidate>, worktree: &Path) -> Vec<String> {
    open.into_iter()
        .filter(|candidate| candidate.worktree.starts_with(worktree))
        .map(|candidate| candidate.title)
        .collect()
}

/// What to print instead of removing, when `keep` and `delete_branch` don't
/// allow it. A blocked worktree's plan already says why.
fn refused_plan(
    plan: &RemovalPlan,
    described: &str,
    keep: Keep,
    delete_branch: bool,
) -> Option<String> {
    let reason = plan.permits(keep, delete_branch).err()?;
    Some(match plan.inspection.verdict {
        Verdict::Blocked(_) => described.to_owned(),
        _ => format!("{described}\n\n{reason}"),
    })
}

/// The plan's verdict, then the open candidates filed from the worktree, what
/// it counted and what removal deletes.
fn plan_human(plan: &RemovalPlan, open_candidates: &[String]) -> String {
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
    lines.extend(
        cagents::candidates::losing_checkout(open_candidates)
            .map(|told| super::format::visible(&told)),
    );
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

/// What a removal did to a worktree of which its plan gave this `verdict`. The
/// snapshot is in that device's repository alone, so the command to restore it
/// names the device.
fn removed_human(removed: &Removed, verdict: &Verdict) -> String {
    let mut lines = vec![format!("Removed {}", removed.path.display())];
    if let Some(snapshot) = &removed.snapshot {
        let refname = &snapshot.refname;
        // No plan names the others, which are kept unasked.
        let held = if matches!(verdict, Verdict::Unsaved { .. }) {
            "Unsaved work is"
        } else {
            "Commits it had moved away from are"
        };
        lines.push(format!(
            "{held} in {refname}; bring the worktree back with `{} work restore {}`",
            super::format::program(),
            refname.rsplit('/').next().unwrap_or(refname),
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
    let current_scope = match (&arguments.project, arguments.all) {
        (None, false) => daemon.here_scope()?,
        _ => CurrentScope::Unplaced,
    };
    let (placed, non_git) = match &current_scope {
        CurrentScope::Git(repository) => (Some(repository.clone()), NonGitContext::None),
        CurrentScope::Folder(name) => (None, NonGitContext::Folder(name.as_str())),
        CurrentScope::OnlyFolders => (None, NonGitContext::OnlyFolders),
        CurrentScope::Unplaced => (None, NonGitContext::None),
    };
    let program = super::format::program();
    let named = arguments
        .project
        .as_ref()
        .map(|project| project.display().to_string());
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
    let holders_shown = !board.items.is_empty()
        && (arguments.fields.is_empty() || selects_holders(&arguments.fields));
    // The board is worth listing without its holders.
    let mut reads_on = true;
    let (holders, holders_unavailable) = if holders_shown {
        match daemon.client.work_holders(scope.clone()) {
            Ok(Some(holders)) => (holders, None),
            Ok(None) => (Holders::default(), Some(holders_need_update())),
            Err(error) => {
                reads_on = false;
                (Holders::default(), Some(error.told()))
            }
        }
    } else {
        (Holders::default(), None)
    };
    // A failed read may leave its reply behind for the next, so this is the
    // last, and is left out after one.
    let sessions_shown =
        arguments.fields.is_empty() || arguments.fields.iter().any(|field| field == "sessions");
    if reads_on && sessions_shown && board.items.iter().any(|item| !item.sessions.is_empty()) {
        let standings = super::sessions::standings(&mut daemon.client);
        cagents::work::tell_standings(&mut board, &standings);
    }
    // The card of the worktree this shell is in is always listed.
    let current =
        local_directory().and_then(|directory| current_worktree(&board.items, &directory));
    let listing = Listing {
        column: arguments.column,
        limit: arguments.limit.unwrap_or(DEFAULT_LIMIT),
        width: super::budget::line_width(),
        program: &program,
        project: named.as_deref(),
        all: arguments.all,
        placed: placed.is_some(),
        non_git,
        current: current.as_deref(),
        holders: &holders,
        holders_unavailable: holders_unavailable.as_deref(),
    };
    let now_ms = cagents::chat::now_ms().unwrap_or_default();
    Ok(super::format::listing_output(
        "work.list",
        board,
        super::human_output(),
        |board| board_human(&board, &listing, now_ms),
        |board| board_json(&board, &scope, &listing, &arguments.fields, now_ms),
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

/// Why the listing has no Git work board for the current directory or workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NonGitContext<'a> {
    None,
    /// The current directory is inside an open plain-folder project, or a single
    /// plain folder is the only open project.
    Folder(&'a str),
    /// Multiple open projects are all plain folders.
    OnlyFolders,
}

/// How a board is listed: the column it was filtered to, how many cards
/// of each column to show, how the command that listed it named this
/// program and its projects, so a hint can extend it, whether its project
/// was the current directory's, that directory, and who holds the cards.
struct Listing<'a> {
    column: Option<Column>,
    limit: usize,
    width: usize,
    program: &'a str,
    /// `--project`'s value, as given to the command.
    project: Option<&'a str>,
    all: bool,
    placed: bool,
    non_git: NonGitContext<'a>,
    /// The worktree this shell is in, if the board has its card.
    current: Option<&'a Path>,
    holders: &'a Holders,
    /// Why the daemon could not say who holds the cards.
    holders_unavailable: Option<&'a str>,
}

struct ListedCards<'a> {
    visible: Vec<&'a Item>,
    omitted: BTreeMap<Column, usize>,
}

impl Listing<'_> {
    /// The session that holds the card `item`.
    fn holder(&self, item: &Item) -> Option<&Contributor> {
        self.holders.of(&item.project, &item.key)
    }

    /// What became of the problems of the pull request of `item`.
    fn sent_back(&self, item: &Item) -> Option<&SendBack> {
        let pull_request = item.pull_request.as_ref()?;
        self.holders.sent_back(&item.project, pull_request.number)
    }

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

/// Whether any of the `fields` asked for comes from reading who holds each card.
fn selects_holders(fields: &[String]) -> bool {
    fields
        .iter()
        .any(|field| matches!(field.as_str(), "holder" | "sent_back"))
}

/// The listed board as `--json` reports it: the scope it was asked for,
/// each project once, with the default branch its cards compare against,
/// and the cards the listing shows, newest activity first, as compact rows.
/// `omitted` counts the cards of each column the limit left out. While the
/// daemon still reads what earlier sessions did, `reading_holders` says that
/// a card may miss its holder, and `holders_unavailable` why none is known.
/// With `selected` fields, only the cards, with only those fields, `omitted`,
/// and, where `holder` or `sent_back` is one of them, what is said of holders.
fn board_json(
    board: &Board,
    scope: &Scope,
    listing: &Listing<'_>,
    selected: &[String],
    now_ms: u64,
) -> Value {
    let listed = listing.select(&board.items);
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
                listing.holder(item),
                listing.sent_back(item),
                bases.get(item.project.as_path()).copied().flatten(),
                detail,
                now_ms,
            )
        })
        .collect();
    if detail == Detail::Complete {
        let holders = selects_holders(selected);
        return Row::new(Detail::Sparse)
            .put("cards", super::fields::select(cards, selected))
            .put("omitted", &listed.omitted)
            .put(
                "holders_unavailable",
                listing.holders_unavailable.filter(|_| holders),
            )
            .put("reading_holders", holders && listing.holders.reading)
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
        .put("holders_unavailable", listing.holders_unavailable)
        .put("reading_holders", listing.holders.reading)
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
/// unless open, `conflicts` when open with merge conflicts, check outcome
/// and review, `unpushed` when the local head is not in it and, while it is
/// open, `unpulled` when it has commits the local head lacks; neither is
/// said while Git has not answered. Its
/// `holder` is the session that last opened the pull request, pushed to its
/// branch or edited files there, wherever it works; `sent_back` says what became
/// of the pull request's problems, as the text listing does, and whether they
/// wait for the user; its `sessions` are those in its
/// worktree, with their ID and state, which a terminal with no observed agent
/// does not have. `active_at` is in Unix seconds.
fn card_json(
    item: &Item,
    holder: Option<&Contributor>,
    sent_back: Option<&SendBack>,
    project_base: Option<&str>,
    detail: Detail,
    now_ms: u64,
) -> Value {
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
            .put(
                "conflicts",
                pull_request_conflicts(pull.state, pull.mergeable),
            )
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
                .put("state", state_word(session))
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
        .put(
            "holder",
            holder.map(|holder| holder_json(holder, now_ms, detail)),
        )
        .put(
            "sent_back",
            sent_back
                .and_then(|state| Some((state, state.label()?)))
                .map(|(state, label)| {
                    Row::new(detail)
                        .put("label", label)
                        .put("needs_you", state.needs_you())
                        .into_value()
                }),
        )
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

const HEADERS: [&str; 10] = [
    "CARD",
    "PROJECT",
    "ACTIVITY",
    "BASE",
    "CHANGES",
    "PULL REQUEST",
    "TICKET",
    "HOLDER",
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
    let holders: Vec<String> = cards
        .visible
        .iter()
        .filter_map(|item| listing.holder(item))
        .map(|holder| holder.session.to_string())
        .collect();
    let length = super::format::abbreviation(holders.iter().map(String::as_str));
    let (columns, rows): (Vec<_>, Vec<_>) = Column::ALL
        .into_iter()
        .filter_map(|column| {
            let rows: Vec<_> = cards
                .visible
                .iter()
                .filter(|item| item.column == column)
                .map(|item| {
                    let holder = listing
                        .holder(item)
                        .map(|holder| holder_cell(holder, length, now_ms));
                    let mut row = row(item, holder, listing.sent_back(item), root, now_ms);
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
            super::budget::fitted_table_of(
                HEADERS,
                rows,
                kept,
                super::budget::Fit {
                    flex: 0,
                    paths: &[9],
                },
                listing.width,
                "",
            ),
        ));
    }
    let empty_board = sections.is_empty();
    if empty_board {
        let empty = match listing.non_git {
            NonGitContext::Folder(name) => format!(
                "Project {} is not a Git repository, so it has no work board.",
                super::format::plain(name)
            ),
            NonGitContext::OnlyFolders => {
                "None of the open projects are Git repositories, so there is no work board."
                    .to_owned()
            }
            NonGitContext::None => {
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
                empty
            }
        };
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
        .chain(listing.holders_unavailable.map(|reason| {
            format!(
                "Who holds each card could not be looked up: {}",
                super::format::plain(reason)
            )
        }))
        .chain(listing.holders.reading.then(|| {
            "The background service is still reading what earlier chats did, so a card may miss its holder."
                .to_owned()
        }))
        .chain(match listing.non_git {
            NonGitContext::Folder(name) if !empty_board => Some(format!(
                "Project {} is not a Git repository, so it has no work board; showing other open projects.",
                super::format::plain(name)
            )),
            _ => None,
        })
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
        (Some(project), _) => format_project(project),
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
    let project_flag = |project: &cagents::work::Project| {
        let value = if board
            .projects
            .iter()
            .filter(|other| other.name.eq_ignore_ascii_case(&project.name))
            .count()
            > 1
        {
            project
                .root
                .as_deref()
                .unwrap_or(project.repository.as_path())
                .display()
                .to_string()
        } else {
            project.name.clone()
        };
        format_project(&value)
    };
    // `work show` and `work rm CARD` look in this directory's project when
    // placed, or across every open project otherwise (which is unambiguous only
    // when just one project is open). `work rm --landed` refuses to run without
    // a project unless placed in one or given `--project`.
    let project = match (single, listing.project) {
        (_, Some(project)) => format_project(project),
        (Some(project), None) if listing.all || (!listing.placed && board.projects.len() > 1) => {
            project_flag(project)
        }
        (Some(_), None) => String::new(),
        (None, None) => " --project PROJECT".into(),
    };
    if !cards.visible.is_empty() {
        steps.push((
            format!("{program} work show CARD{project}"),
            "shows one and who worked on it",
        ));
    }
    if listing.placed
        || (empty_board
            && matches!(listing.non_git, NonGitContext::Folder(_))
            && !board.projects.is_empty())
    {
        steps.push((format!("{program} work --all"), "lists every project"));
    }
    if columns.contains(&Column::Landed) {
        let landed = |item: &&Item| item.column == Column::Landed && item.worktree.is_some();
        let several = board.items.iter().filter(landed).count() > 1;
        steps.push(match (several, single) {
            (true, Some(only)) => {
                let landed_project = match listing.project {
                    Some(project) => format_project(project),
                    None if listing.placed => String::new(),
                    None => project_flag(only),
                };
                (
                    format!("{program} work rm --landed{landed_project} --dry-run"),
                    "shows which landed worktrees can all go",
                )
            }
            _ => (
                format!("{program} work rm CARD{project} --dry-run"),
                "shows what removing a landed worktree loses",
            ),
        });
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

/// Whether a pull request has merge conflicts with its base branch:
/// `Some(true)` / `Some(false)` when open and GitHub has answered, `None`
/// while open and unknown, and `Some(false)` once closed or merged.
fn pull_request_conflicts(state: PullRequestState, mergeable: Option<bool>) -> Option<bool> {
    match state {
        PullRequestState::Open => mergeable.map(|clean| !clean),
        PullRequestState::Closed | PullRequestState::Merged => Some(false),
    }
}

/// How a pull request stands: "open, conflicts, checks pass, review required".
fn pull_request_standing(
    state: PullRequestState,
    draft: bool,
    mergeable: Option<bool>,
    checks: Option<CheckOutcome>,
    review: Option<Review>,
) -> String {
    let conflicts = (pull_request_conflicts(state, mergeable) == Some(true)).then_some("conflicts");
    let state = match (state, draft) {
        (PullRequestState::Open, true) => "draft",
        (PullRequestState::Open, false) => "open",
        (PullRequestState::Closed, true) => "closed draft",
        (PullRequestState::Closed, false) => "closed",
        (PullRequestState::Merged, _) => "merged",
    };
    let checks = checks.map(|outcome| match outcome {
        CheckOutcome::Passing => "checks pass",
        CheckOutcome::Pending => "checks pending",
        CheckOutcome::Failing => "checks fail",
        CheckOutcome::Cancelled => "checks cancelled",
        CheckOutcome::Skipped => "checks skipped",
    });
    let review = review.map(|review| match review {
        Review::Approved => "approved",
        Review::ChangesRequested => "changes requested",
        Review::Required => "review required",
    });
    std::iter::once(state)
        .chain(conflicts)
        .chain(checks)
        .chain(review)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A card's cells, with its `holder`'s and, beside its pull request, what
/// became of that one's problems. `root` is the primary checkout of the
/// one project a listing shows, which its worktree is shown relative to;
/// across projects the worktree is shown in full.
fn row(
    item: &Item,
    holder: Option<String>,
    sent_back: Option<&SendBack>,
    root: Option<&Path>,
    now_ms: u64,
) -> [String; 10] {
    // A detached worktree is called by its folder, as in the app. Its path,
    // which names it to other commands, is in its WORKTREE cell.
    let mut card = match &item.key {
        ItemKey::Worktree(_) => match (&item.branch, item.git_name()) {
            (Some(branch), _) => branch.clone(),
            (None, Some(folder)) => format!("{folder} (detached)"),
            (None, None) => "(detached)".to_owned(),
        },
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
            let mut standing = pull_request_standing(
                pull_request.state,
                pull_request.draft,
                pull_request.mergeable,
                pull_request.checks.and_then(|checks| checks.outcome()),
                pull_request.review,
            );
            if unpushed(pull_request, item.head_comparison) == Some(true) {
                standing.push_str(", unpushed");
            }
            if item.head_comparison.and_then(|compared| compared.unpulled) == Some(true) {
                standing.push_str(", unpulled");
            }
            let problems = sent_back
                .and_then(SendBack::label)
                .map(|label| format!(". {}", super::format::plain(&label)))
                .unwrap_or_default();
            format!("#{} {standing}{problems}", pull_request.number)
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
        holder.unwrap_or_else(|| "-".into()),
        sessions(&item.sessions),
        item.worktree.as_ref().map_or_else(
            || "-".to_owned(),
            |worktree| super::format::location(&worktree.path, root),
        ),
    ]
}

/// What a session is doing, in the words of `cagents ls --json`, save that
/// it names what a wait is for. A terminal with no observed agent has no
/// state.
fn state_word(session: &cagents::work::Session) -> Option<Value> {
    Some(match session.shown()? {
        Shown::Reported(activity) => word(activity),
        shown => shown.word().replace(' ', "_").into(),
    })
}

/// A card's sessions counted by what they are doing, busiest first:
/// "2 working, 3 idle", then terminals with no observed agent, which have
/// no state: "1 shell". `cagents ls` lists them, in the same words.
fn sessions(sessions: &[cagents::work::Session]) -> String {
    use cagents::agent::{ActivityState, standing::Failure};
    const ORDER: [Shown; 14] = [
        Shown::Reported(ActivityState::Working),
        Shown::Stopping,
        Shown::Starting,
        // Every kind of wait counts as waiting.
        Shown::Reported(ActivityState::Waiting),
        Shown::Failed(Failure::Failed),
        Shown::Failed(Failure::Crashed),
        Shown::Failed(Failure::CutOff),
        Shown::Limited,
        Shown::Reported(ActivityState::Background),
        Shown::Reported(ActivityState::LeftRunning),
        Shown::Reported(ActivityState::Scheduled),
        Shown::Reported(ActivityState::Idle),
        Shown::Reported(ActivityState::Unknown),
        Shown::Exited,
    ];
    let count = |name: Option<&str>| {
        sessions
            .iter()
            .filter(|session| session.shown().map(Shown::word) == name)
            .count()
    };
    let shells = count(None);
    let counts = ORDER
        .into_iter()
        .map(|shown| (count(Some(shown.word())), shown.word()))
        .chain([(shells, if shells == 1 { "shell" } else { "shells" })])
        .filter(|(count, _)| *count > 0)
        .map(|(count, name)| format!("{count} {name}"))
        .collect::<Vec<_>>();
    if counts.is_empty() {
        "-".into()
    } else {
        counts.join(", ")
    }
}

mod landed;
mod merge;
mod restore;
#[cfg(test)]
mod tests;
