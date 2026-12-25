//! A device window's GitHub. The device's gh reads each project's pull
//! requests and creates new ones, so the sidebar shows a device checkout's
//! pull request and checks, and the project's pull requests, as a local
//! window shows its own. A pull request opens in this window, a repository on
//! GitHub.

use super::*;
use crate::repository::{GitHubRead, RepositoryRequest};

#[derive(Default)]
pub(super) struct State {
    projects: HashMap<ProjectId, Project>,
    /// The last pull request the device was asked to create, for tests to
    /// see what was asked.
    #[cfg(test)]
    pub(super) created: Option<RepositoryRequest>,
}

#[derive(Default)]
struct Project {
    /// The checkouts the device last listed, which pull requests match.
    records: Vec<(WorktreeRecord, Option<StatusSnapshot>)>,
    /// Where each checkout's branch pushes, as the device last said.
    heads: HashMap<PathBuf, GitHubRepoKey>,
    reading: bool,
    /// Something changed on GitHub while it was being read, such as a pull
    /// request this window created, so it is read again.
    again: bool,
    /// The remote daemon returned while a read of this project was still in
    /// flight, so a conditional re-read runs once that stale read settles.
    reread_after_return: bool,
    /// A read of this project lost its connection to the device, so it should
    /// be read again once the remote daemon returns.
    transport_lost: bool,
    /// Why this device can't read GitHub for the window, when it predates
    /// asking it to, and when it said so.
    outdated: Option<(String, Instant)>,
    /// The last request sent, for tests to see what was asked.
    #[cfg(test)]
    sent: Option<RepositoryRequest>,
}

/// How long a device too old to read GitHub isn't asked again, unless
/// someone refreshes its project or updates it from this window.
const OUTDATED_FOR: Duration = Duration::from_secs(10 * 60);

/// What a device too old to read GitHub for the window says, for one named
/// `device`.
fn outdated(device: Option<&str>) -> String {
    match device {
        Some(device) => format!(
            "{device} has an older cagents that can't show its pull requests here. Update {device} to see them."
        ),
        None => "This device has an older cagents that can't show its pull requests here. Update it to see them.".into(),
    }
}

/// Why a device window's Create pull request can't go ahead once its
/// project has left the window.
pub(super) const PROJECT_CLOSED: &str = "This project is no longer open in this window, so its pull request can't be created. Open the project again, then create it.";

impl State {
    /// Drops what a project that left the window was read to have.
    pub(super) fn forget(&mut self, project_id: ProjectId) {
        self.projects.remove(&project_id);
    }
}

impl Cagents {
    /// The polling budget scope shared by this device window's sidebar GitHub
    /// reads and pull-request review panes.
    pub(super) fn device_polling_scope() -> String {
        cagents_source_control::device_polling_scope(
            crate::device::selected().map(|device| device.name.as_str()),
        )
    }

    /// The GitHub host (authority) last established for a device project,
    /// preserved across transient failures and rate limits via
    /// `review_repositories`.
    pub(super) fn device_github_host(&self, project_id: ProjectId) -> Option<String> {
        self.repository_load
            .read_repository(project_id)
            .map(GitHubRepoKey::authority)
    }

    /// Outdated-device guidance recorded for `project_id`, if the device
    /// predates repository GitHub requests.
    pub(super) fn device_outdated_reason(&self, project_id: ProjectId) -> Option<String> {
        self.device_github
            .projects
            .get(&project_id)
            .and_then(|state| state.outdated.as_ref())
            .map(|(reason, _)| reason.clone())
    }

    /// Lifts transient transport failure backoff on the current device's
    /// polling scope (preserving active GitHub rate limits), catches up
    /// pull-request panes, and re-reads device GitHub state for open projects
    /// whose read was interrupted or failed while the remote daemon was away.
    pub(super) fn device_daemon_returned_pull_requests(&mut self) -> Task<Message> {
        let scope = Self::device_polling_scope();
        let mut hosts = std::collections::HashSet::new();
        let mut in_flight = Vec::new();
        let mut projects_to_reread = Vec::new();
        for project in &self.sidebar_model.projects {
            if let Some(host) = self.device_github_host(project.id) {
                hosts.insert(host);
            }
            if project.kind != ProjectKind::Git || project.unreachable.is_some() {
                continue;
            }
            let state = self.device_github.projects.get(&project.id);
            let availability = self.repository_load.github_availability.get(&project.id);
            if state.is_some_and(|state| state.reading) {
                in_flight.push(project.id);
            } else if state.is_some_and(|state| state.transport_lost)
                || (availability.is_none() && state.is_some())
                || availability.is_some_and(GitHubAvailability::is_out_of_reach)
            {
                projects_to_reread.push(project.id);
            }
        }
        for runtime in self.cards.values() {
            if let CardRuntime::PullRequests(pane) = runtime
                && let Some(source) = pane.review.source()
            {
                hosts.insert(source.repository.authority());
            }
        }
        for project_id in in_flight {
            if let Some(state) = self.device_github.projects.get_mut(&project_id) {
                state.reread_after_return = true;
            }
        }
        crate::github::polling::with_scope(&scope, || {
            for host in &hosts {
                crate::github::polling::succeeded(host);
            }
        });
        let mut tasks = vec![self.catch_up_pull_requests(None)];
        for project_id in projects_to_reread {
            tasks.push(self.read_device_github(project_id, true));
        }
        Task::batch(tasks)
    }

    /// Asks the device again for every project it was too old to read
    /// GitHub for, once it has been updated from this window.
    pub(super) fn device_updated_github(&mut self) -> Task<Message> {
        let outdated: Vec<ProjectId> = self
            .device_github
            .projects
            .iter_mut()
            .filter_map(|(id, project)| project.outdated.take().map(|_| *id))
            .collect();
        Task::batch(
            outdated
                .into_iter()
                .map(|project_id| self.read_device_github(project_id, false)),
        )
    }

    /// Matches the checkouts a device read just listed to the pull requests
    /// already known, so their badges stay through the read, then asks the
    /// device's GitHub again. `asked` is a read someone asked for, which
    /// reads the listing even if GitHub says nothing changed.
    pub(super) fn device_checkouts_listed(
        &mut self,
        project_id: ProjectId,
        records: Vec<WorktreeRecord>,
        asked: bool,
    ) -> Task<Message> {
        let state = self.device_github.projects.entry(project_id).or_default();
        state.records = records.into_iter().map(|record| (record, None)).collect();
        if asked {
            state.outdated = None;
        }
        self.show_device_github(project_id);
        // Only a read someone asked for reads the listing regardless; any
        // other, whatever GitHub last said, costs one conditional request
        // when nothing changed.
        self.read_device_github(project_id, !asked)
    }

    /// Asks the device's gh for a project's GitHub state, unless it is being
    /// asked already or can't be.
    pub(super) fn read_device_github(
        &mut self,
        project_id: ProjectId,
        revalidate: bool,
    ) -> Task<Message> {
        let Some(project) = self.sidebar_model.project(project_id) else {
            return Task::none();
        };
        if project.kind != ProjectKind::Git || project.unreachable.is_some() {
            return Task::none();
        }
        let worktree = project.primary_worktree().to_path_buf();
        let host = self.device_github_host(project_id);
        let state = self.device_github.projects.entry(project_id).or_default();
        if state
            .outdated
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() < OUTDATED_FOR)
        {
            return Task::none();
        }
        if let Some(GitHubAvailability::RateLimited { limit }) =
            self.repository_load.github_availability.get(&project_id)
            && crate::github::polling::now() < limit.retry_at
        {
            return Task::none();
        }
        if let Some(host) = host.as_deref() {
            let scope = Self::device_polling_scope();
            if crate::github::polling::with_scope(&scope, || {
                crate::github::polling::rate_limit(host)
            })
            .is_some()
            {
                return Task::none();
            }
        }
        if state.reading {
            state.again |= !revalidate;
            return Task::none();
        }
        state.reading = true;
        let branches = state
            .records
            .iter()
            .filter(|(record, _)| !record.detached && !record.bare)
            .filter_map(|(record, _)| {
                let branch = record.branch.as_deref()?.strip_prefix("refs/heads/")?;
                Some((record.path.clone(), branch.to_owned()))
            })
            .collect();
        let request = RepositoryRequest::GitHub {
            worktree,
            revalidate,
            branches,
        };
        #[cfg(test)]
        {
            state.sent = Some(request.clone());
        }
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                cagents_source_control::answer_repository(request, &CancellationToken::default())?
                    .into_github()
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::DeviceGitHubRead { project_id, result }
        })
    }

    /// Drops the pull requests and owner picture of a project whose repository
    /// went from its folder.
    pub(super) fn leave_device_github(&mut self, project_id: ProjectId) -> Task<Message> {
        self.device_github_read(
            project_id,
            Ok(GitHubRead {
                availability: GitHubAvailability::NotAssociated,
                head_repositories: Vec::new(),
                remotes: Some(Vec::new()),
            }),
        )
    }

    pub(super) fn device_github_read(
        &mut self,
        project_id: ProjectId,
        result: Result<GitHubRead, String>,
    ) -> Task<Message> {
        let prior_host = self.device_github_host(project_id);
        let Some(state) = self.device_github.projects.get_mut(&project_id) else {
            return Task::none();
        };
        state.reading = false;
        let again = std::mem::take(&mut state.again);
        let reread_after_return = std::mem::take(&mut state.reread_after_return);
        let Some(project) = self.sidebar_model.project(project_id) else {
            self.device_github.projects.remove(&project_id);
            return Task::none();
        };
        let mut remotes = None;
        let availability = match result {
            // Asked before its repository went, and Git may have found the one
            // around the folder.
            _ if project.kind == ProjectKind::Folder => {
                state.heads.clear();
                remotes = Some(Vec::new());
                GitHubAvailability::NotAssociated
            }
            Ok(read) => {
                state.transport_lost = false;
                state.heads = read.head_repositories.into_iter().collect();
                remotes = read.remotes;
                read.availability
            }
            Err(error) if cagents_source_control::predates_request(&error) => {
                state.transport_lost = false;
                let reason = outdated(crate::device::selected().map(|device| device.name.as_str()));
                state.outdated = Some((reason.clone(), Instant::now()));
                state.heads.clear();
                self.repository_load.github_availability.remove(&project_id);
                self.repository_load.review_repositories.remove(&project_id);
                if let Some(row) = self
                    .sidebar_model
                    .projects
                    .iter_mut()
                    .find(|project| project.id == project_id)
                {
                    row.revoke_github();
                    row.github_refusal = Some("Update cagents to open pull requests from here.");
                    row.github_status = reason;
                }
                self.show_device_github(project_id);
                return self.open_pending_pull_requests(project_id);
            }
            Err(detail) if crate::github::is_device_transport_failure(&detail) => {
                state.transport_lost = true;
                if matches!(
                    self.repository_load.github_availability.get(&project_id),
                    Some(GitHubAvailability::Ready { .. })
                ) {
                    tracing::debug!(
                        project = %project_id,
                        %detail,
                        "device GitHub read lost its connection; keeping last known pull requests until reconnect"
                    );
                    return if again {
                        self.read_device_github(project_id, false)
                    } else if reread_after_return {
                        self.read_device_github(project_id, true)
                    } else {
                        Task::none()
                    };
                }
                GitHubAvailability::Failed { detail }
            }
            Err(detail) => {
                state.transport_lost = false;
                GitHubAvailability::Failed { detail }
            }
        };
        let scope = Self::device_polling_scope();
        match &availability {
            GitHubAvailability::Ready { repository_key, .. } => {
                self.repository_load
                    .review_repositories
                    .insert(project_id, repository_key.clone());
                let host = repository_key.authority();
                crate::github::polling::with_scope(&scope, || {
                    crate::github::polling::succeeded(&host);
                });
            }
            GitHubAvailability::RateLimited { limit } => {
                if let Some(host) = prior_host.as_deref() {
                    crate::github::polling::with_scope(&scope, || {
                        crate::github::polling::pause(host, limit.clone().with_resource("graphql"));
                    });
                }
            }
            GitHubAvailability::MissingCli
            | GitHubAvailability::UnsupportedCli
            | GitHubAvailability::Unauthenticated
            | GitHubAvailability::NotAssociated => {
                self.repository_load.review_repositories.remove(&project_id);
            }
            GitHubAvailability::Loading { .. } | GitHubAvailability::Failed { .. } => {}
        }
        let mut avatar = Task::none();
        if let Some(row) = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
        {
            row.github_ready = availability.repository_key().is_some();
            row.github_refusal = availability.refusal();
            if let Some(remotes) = remotes {
                row.default_remote =
                    crate::repository::preferred_remote_name(remotes.iter().map(String::as_str))
                        .map(str::to_owned);
            }
            if let GitHubAvailability::Ready {
                pull_requests,
                read,
                ..
            } = &availability
            {
                row.replace_pull_requests(
                    pull_requests
                        .iter()
                        .map(|(pr, _)| {
                            SidebarPullRequest::from_github(project_id, pr).read_by(*read)
                        })
                        .collect(),
                );
            }
            if !row.github_ready {
                row.revoke_github();
            }
            row.github_status = availability.label().into();
            avatar = self
                .project_ui
                .project_avatar_task(row, &availability, None);
        }
        // A device's successful read confirms its pull requests' states, as
        // this computer's polls do, for every list and link that shows them.
        if let GitHubAvailability::Ready { read, .. } = &availability {
            self.refresh_ui.listed_at_time(
                project_id,
                read.map_or_else(unix_ms, |read| read.at_unix_ms),
            );
        }
        self.show_listed_pull_requests(project_id, &availability);
        self.show_device_github(project_id);
        let should_reread_after_return = reread_after_return
            && (matches!(availability, GitHubAvailability::Ready { .. })
                || availability.is_out_of_reach());
        self.repository_load
            .github_availability
            .insert(project_id, availability);
        // Restored or early-opened device pull-request panes wait on this
        // availability to bind their source and open any saved PR number.
        let pending = self.open_pending_pull_requests(project_id);
        if again {
            return Task::batch([avatar, pending, self.read_device_github(project_id, false)]);
        }
        if should_reread_after_return {
            return Task::batch([avatar, pending, self.read_device_github(project_id, true)]);
        }
        Task::batch([avatar, pending])
    }

    /// Gives each of a project's checkout rows the repository its branch
    /// pushes to and the pull request of that branch, as the device last
    /// read them.
    pub(super) fn show_device_github(&mut self, project_id: ProjectId) {
        let Some(state) = self.device_github.projects.get(&project_id) else {
            return;
        };
        let Some(row) = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
        else {
            return;
        };
        for worktree in &mut row.worktrees {
            worktree.head_repository = state.heads.get(&worktree.path).cloned();
        }
        apply_attached_worktree_prs(row, &state.records, &[]);
        row.show_newest_pull_requests(&self.pull_request_observations);
    }

    /// Opens a device project's repository on GitHub, or says why it can't.
    pub(super) fn open_device_github(&mut self, project_id: ProjectId) -> Task<Message> {
        let Some(key) = self
            .repository_load
            .github_availability
            .get(&project_id)
            .and_then(GitHubAvailability::repository_key)
        else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                self.github_missing(project_id),
            ));
            return Task::none();
        };
        match Url::parse(&format!(
            "https://{}/{}/{}",
            key.authority(),
            key.owner,
            key.name
        )) {
            Ok(url) => self.open_clicked_link(url),
            Err(error) => {
                self.status = Some(TransientNotice::failure(
                    Raised::Asked,
                    "Couldn't open the repository on GitHub: its address isn't valid.",
                    error,
                ));
                Task::none()
            }
        }
    }

    /// The device checkout whose gh creates a device window's pull request:
    /// the dialog's own, or else its project's main checkout. A project that
    /// left the window has neither, and the dialog stays open to say so.
    fn device_pull_request_worktree(
        &self,
        project_id: ProjectId,
        worktree: Option<&Path>,
    ) -> Result<PathBuf, &'static str> {
        if let Some(worktree) = worktree {
            return Ok(worktree.to_path_buf());
        }
        self.sidebar_model
            .project(project_id)
            .map(|project| project.primary_worktree().to_path_buf())
            .ok_or(PROJECT_CLOSED)
    }

    /// What a device window's Create pull request asks the device: to
    /// create `request` in the dialog's checkout, or its project's main one.
    pub(super) fn device_pull_request(
        &self,
        project_id: ProjectId,
        worktree: Option<&Path>,
        request: &crate::github::CreatePullRequestRequest,
    ) -> Result<RepositoryRequest, &'static str> {
        let request = RepositoryRequest::CreatePullRequest {
            worktree: self.device_pull_request_worktree(project_id, worktree)?,
            request: request.clone(),
        };
        Ok(request)
    }

    /// Why a project, a device's or this computer's, has no GitHub repository
    /// to act on.
    pub(super) fn github_missing(&self, project_id: ProjectId) -> String {
        if let Some(reason) = self
            .device_github
            .projects
            .get(&project_id)
            .and_then(|state| state.outdated.as_ref())
            .map(|(reason, _)| reason.clone())
        {
            return reason;
        }
        match self.repository_load.github_availability.get(&project_id) {
            Some(availability) => availability.guidance(),
            None => "GitHub hasn't been read for this project yet. Try again in a moment.".into(),
        }
    }
}

/// `gh pr create` for a device window's dialog, run by the device's gh as
/// [`Cagents::device_pull_request`] asks.
pub(super) fn create_on_device(
    request: RepositoryRequest,
) -> Result<crate::github::PullRequestCreationOutcome, PullRequestNotSent> {
    device_creation(
        cagents_source_control::answer_repository(request, &CancellationToken::default()),
        crate::device::selected().map(|device| device.name.as_str()),
    )
}

/// What the device said of a pull request it was asked to create. A device
/// too old to be asked says it should be updated. Any other failure to get
/// its answer, such as the connection dropping or the wait running out, or
/// an answer to some other question, may have come after its gh created the
/// pull request, so the outcome is unknown and the dialog asks before trying
/// again, rather than inviting a duplicate.
fn device_creation(
    answer: Result<crate::repository::RepositoryReply, String>,
    device: Option<&str>,
) -> Result<crate::github::PullRequestCreationOutcome, PullRequestNotSent> {
    let error = match answer {
        Ok(crate::repository::RepositoryReply::PullRequestCreated(outcome)) => {
            return outcome.map_err(PullRequestNotSent::Refused);
        }
        Ok(_) => "it answered a different request".to_owned(),
        Err(error) if cagents_source_control::predates_request(&error) => {
            return Err(PullRequestNotSent::DeviceOutdated(
                device.map(str::to_owned),
            ));
        }
        Err(error) => error,
    };
    Ok(crate::github::PullRequestCreationOutcome::OutcomeUnknown {
        failure: crate::process::process_failure(
            &crate::process::CommandSpec::new("gh"),
            crate::process::ProcessFailureKind::Io,
            &format!(
                "{} didn't answer whether it created the pull request ({error}). Check GitHub before trying again",
                device.unwrap_or("The device")
            ),
            true,
        ),
    })
}

#[cfg(test)]
mod tests;
