//! Shell routing for the shared, bounded review-request coordinator.
use super::*;
use crate::pull_request_review::request_ui::monitor;
pub use monitor::Action;
pub(super) type State = crate::pull_request_review::request_ui::monitor::Monitor;

/// Per-project GitHub availability, review-request bindings/watches, and
/// monotonically ordered repository load generations owned by [`Cagents`].
#[derive(Default)]
pub(super) struct RepositoryLoadState {
    pub(super) github_availability: window_state::GitHubAvailabilityMap,
    /// Locally derived read identity; never grants GitHub mutation authority.
    pub(super) review_repositories: HashMap<ProjectId, GitHubRepoKey>,
    pub(super) review_watches: HashMap<ProjectId, Watch>,
    /// The generation of the latest load of each project. Every generation is
    /// drawn from `sequence`, so generations of different projects are ordered
    /// too: a load that reaches another project's repository can tell whether
    /// that project has been loaded since it began.
    pub(super) generations: HashMap<ProjectId, u64>,
    pub(super) pr_cancellations: HashMap<ProjectId, CancellationToken>,
    pub(super) sequence: u64,
}

impl RepositoryLoadState {
    /// The GitHub repository `project`'s pull requests are read from: the one
    /// gh last resolved, which outlives a refresh that fails, or else the one
    /// its remotes name.
    pub(super) fn read_repository(&self, project: ProjectId) -> Option<&GitHubRepoKey> {
        self.github_availability
            .get(&project)
            .and_then(GitHubAvailability::repository_key)
            .or_else(|| {
                self.review_watches
                    .get(&project)
                    .map(|watch| &watch.repository)
            })
            .or_else(|| self.review_repositories.get(&project))
    }

    /// Takes `repository`, which `project`'s remotes name, as the one to read
    /// from until GitHub has been asked, unless the project closed since.
    pub(super) fn identify(&mut self, project: ProjectId, repository: GitHubRepoKey) {
        if self.generations.contains_key(&project) {
            self.review_repositories
                .entry(project)
                .or_insert(repository);
        }
    }

    /// Allocates the next globally ordered load generation for `project` and
    /// records it as the active generation for stale-reply filtering.
    pub(super) fn next_generation(&mut self, project: ProjectId) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        self.generations.insert(project, self.sequence);
        self.sequence
    }

    /// Replaces any in-flight PR lookup cancellation token for `project`,
    /// cancelling the superseded lookup.
    pub(super) fn reset_pr_load(&mut self, project: ProjectId) {
        if let Some(previous) = self
            .pr_cancellations
            .insert(project, CancellationToken::new())
        {
            previous.cancel();
        }
    }

    /// Cancels and removes any in-flight PR lookup for `project`.
    pub(super) fn cancel_pr_load(&mut self, project: &ProjectId) {
        if let Some(token) = self.pr_cancellations.remove(project) {
            token.cancel();
        }
    }

    /// Drops all per-project repository load, GitHub availability, review
    /// binding/watch, and PR lookup cancellation state for a closing project.
    pub(super) fn forget_project(&mut self, project: ProjectId) {
        self.github_availability.remove(&project);
        self.review_repositories.remove(&project);
        self.review_watches.remove(&project);
        self.generations.remove(&project);
        self.cancel_pr_load(&project);
    }
}

#[cfg(test)]
mod repository_load_state_tests {
    use super::*;

    #[test]
    fn generations_advance_monotonically_and_cancel_pr_loads() {
        let mut state = RepositoryLoadState::default();
        let first = ProjectId::new();
        let second = ProjectId::new();
        assert_eq!(state.next_generation(first), 1);
        assert_eq!(state.next_generation(second), 2);
        assert_eq!(state.generations.get(&first), Some(&1));
        assert_eq!(state.generations.get(&second), Some(&2));

        state.reset_pr_load(first);
        let initial = state.pr_cancellations.get(&first).unwrap().clone();
        state.reset_pr_load(first);
        assert!(initial.is_cancelled());
        let replacement = state.pr_cancellations.get(&first).unwrap().clone();
        assert!(!replacement.is_cancelled());

        state.forget_project(first);
        assert!(replacement.is_cancelled());
        assert!(!state.pr_cancellations.contains_key(&first));
        assert!(!state.generations.contains_key(&first));
    }
}

/// A daemon that cannot take alerts leaves only a focused window's own flags
/// to keep current.
const UNAVAILABLE_INTERVAL: Duration = Duration::from_secs(30);

fn review_interval(focused: bool, daemon_unavailable: bool) -> Duration {
    if focused && daemon_unavailable {
        UNAVAILABLE_INTERVAL
    } else {
        monitor::tick_interval(focused)
    }
}

/// GitHub's resolution can differ from the local review cache's repository.
#[derive(Debug, Clone)]
pub(super) struct RepositoryBinding {
    pub(super) local: Option<GitHubRepoKey>,
    pub(super) resolved: Option<ResolvedRepository>,
    remotes: Vec<RemoteBinding>,
}

#[derive(Debug, Clone)]
pub(super) struct ResolvedRepository {
    pub(super) key: GitHubRepoKey,
    pub(super) authenticated: bool,
}

#[derive(Debug, Clone)]
struct RemoteBinding {
    fetch: FetchIdentity,
    gh_default: Option<String>,
}

#[derive(Debug, Clone)]
enum FetchIdentity {
    Repository(GitHubRepoKey),
    // A Git URL rewrite can make a custom URL usable by gh. Keep its identity
    // without retaining credentials that might be embedded in the URL.
    Opaque(blake3::Hash),
}

impl FetchIdentity {
    fn from_url(url: &str) -> Self {
        crate::github::remote_repository_key(url).map_or_else(
            || Self::Opaque(blake3::hash(url.as_bytes())),
            Self::Repository,
        )
    }

    fn repository(&self) -> Option<&GitHubRepoKey> {
        match self {
            Self::Repository(key) => Some(key),
            Self::Opaque(_) => None,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Repository(left), Self::Repository(right)) => left.same_repository(right),
            (Self::Opaque(left), Self::Opaque(right)) => left == right,
            _ => false,
        }
    }
}

impl RemoteBinding {
    fn same_default(&self, other: &Self) -> bool {
        self.gh_default == other.gh_default && self.fetch.matches(&other.fetch)
    }

    fn on_host(&self, key: &GitHubRepoKey) -> bool {
        self.fetch
            .repository()
            .is_some_and(|fetch| fetch.host == key.host && fetch.port == key.port)
    }

    fn names_default(&self, key: &GitHubRepoKey) -> bool {
        match self.gh_default.as_deref() {
            Some("base") => self
                .fetch
                .repository()
                .is_some_and(|fetch| same_repository_path(fetch, key)),
            Some(value) => value.split_once('/').is_some_and(|(owner, name)| {
                owner.eq_ignore_ascii_case(&key.owner) && name.eq_ignore_ascii_case(&key.name)
            }),
            None => false,
        }
    }
}

fn same_repository_path(left: &GitHubRepoKey, right: &GitHubRepoKey) -> bool {
    left.owner.eq_ignore_ascii_case(&right.owner) && left.name.eq_ignore_ascii_case(&right.name)
}

impl RepositoryBinding {
    pub(super) fn from_remotes(
        checkout: &Path,
        remotes: &[crate::repository::RemoteRecord],
    ) -> Self {
        Self {
            local: pull_request_review::ReviewSource::from_remotes(checkout, remotes)
                .map(|source| source.repository),
            resolved: None,
            remotes: remotes
                .iter()
                .filter_map(|remote| {
                    Some(RemoteBinding {
                        fetch: FetchIdentity::from_url(remote.fetch_url.as_deref()?),
                        gh_default: remote.gh_resolved.clone().filter(|value| !value.is_empty()),
                    })
                })
                .collect(),
        }
    }
}

pub(super) struct Watch {
    repository: GitHubRepoKey,
    remotes: Vec<RemoteBinding>,
}

impl Watch {
    fn local_binding_changed(&self, current: &[RemoteBinding]) -> bool {
        let defaults = |remotes: &[RemoteBinding], other: &[RemoteBinding]| {
            remotes
                .iter()
                .filter(|remote| remote.gh_default.is_some())
                .all(|remote| other.iter().any(|candidate| remote.same_default(candidate)))
        };
        if !defaults(&self.remotes, current) || !defaults(current, &self.remotes) {
            return true;
        }
        let direct = |remote: &RemoteBinding| {
            remote
                .fetch
                .repository()
                .is_some_and(|key| key.same_repository(&self.repository))
        };
        let had_direct = self.remotes.iter().any(direct);
        // An unchanged explicit default can name a parent repository with
        // no fetch URL of its own. The default also follows a remote rename.
        if self.remotes.iter().any(|remote| {
            remote.names_default(&self.repository)
                && (!had_direct || remote.on_host(&self.repository))
        }) {
            return false;
        }
        if had_direct {
            return !current.iter().any(direct);
        }
        // A host alias can carry the resolved repository's path. Keep the
        // fetch identities that supported the last resolution, ignoring
        // unrelated remotes and remote names. Without a path match (for
        // example after a server-side rename), keep the full prior evidence.
        let matching_path = |remote: &RemoteBinding| {
            remote
                .fetch
                .repository()
                .is_some_and(|key| same_repository_path(key, &self.repository))
        };
        let has_matching_path = self.remotes.iter().any(matching_path);
        self.remotes.is_empty()
            || self
                .remotes
                .iter()
                .filter(|remote| !has_matching_path || matching_path(remote))
                .any(|previous| {
                    !current
                        .iter()
                        .any(|remote| remote.fetch.matches(&previous.fetch))
                })
    }
}

impl Cagents {
    pub(super) fn update_review_binding(
        &mut self,
        project: ProjectId,
        availability: &GitHubAvailability,
        binding: Option<RepositoryBinding>,
    ) {
        self.update_review_watch(project, availability, binding);
        self.sync_review_request_tracking();
    }

    fn update_review_watch(
        &mut self,
        project: ProjectId,
        availability: &GitHubAvailability,
        binding: Option<RepositoryBinding>,
    ) {
        if let Some(binding) = &binding {
            if let Some(local) = &binding.local {
                self.repository_load
                    .review_repositories
                    .insert(project, local.clone());
            } else {
                self.repository_load.review_repositories.remove(&project);
            }
        }
        // A listing can discover that authentication was lost after the
        // separate auth probe succeeded.
        if availability.needs_setup() {
            self.repository_load.review_watches.remove(&project);
            return;
        }
        let repository = binding
            .as_ref()
            .and_then(|binding| binding.resolved.as_ref())
            .filter(|resolved| resolved.authenticated)
            .map(|resolved| &resolved.key)
            .or_else(|| availability.repository_key());
        if let Some(repository) = repository.cloned() {
            self.repository_load.review_watches.insert(
                project,
                Watch {
                    repository,
                    remotes: binding.map_or_else(Vec::new, |binding| binding.remotes),
                },
            );
        } else if availability.refresh_succeeded()
            && !matches!(availability, GitHubAvailability::NotAssociated if binding.is_some())
        {
            self.repository_load.review_watches.remove(&project);
        } else if let Some(binding) = binding
            && let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.repository_load.review_watches.entry(project)
        {
            let watch = entry.get_mut();
            let host_unassociated = matches!(availability, GitHubAvailability::NotAssociated)
                && binding
                    .remotes
                    .iter()
                    .any(|remote| remote.on_host(&watch.repository));
            match binding.resolved {
                Some(resolved) if watch.repository.same_repository(&resolved.key) => {
                    watch.remotes = binding.remotes;
                }
                Some(_) => {
                    entry.remove();
                }
                // An association check can miss a previously resolved host
                // alias. With the canonical host present, it checked that host.
                None if host_unassociated || watch.local_binding_changed(&binding.remotes) => {
                    entry.remove();
                }
                None => {}
            }
        }
    }

    /// Whether the window looks for review requests in `repository`'s
    /// project.
    pub(super) fn tracks_review_requests(&self, repository: &std::path::Path) -> bool {
        self.sidebar_model.projects.iter().any(|project| {
            project.repository == repository
                && self
                    .repository_load
                    .review_watches
                    .contains_key(&project.id)
        })
    }

    /// Tells each pull request pane whether its review requests are looked
    /// for, so a pane nothing watches doesn't wait on them.
    pub(super) fn sync_review_request_tracking(&mut self) {
        let tracked: Vec<_> = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::PullRequests(pane) => {
                    Some((*card, self.tracks_review_requests(&pane.repository)))
                }
                _ => None,
            })
            .collect();
        for (card, tracked) in tracked {
            if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                pane.review.set_review_requests_tracked(tracked);
            }
        }
    }

    fn watches_review_requests(&self) -> bool {
        !self.repository_load.review_watches.is_empty()
    }

    pub(super) fn review_request_subscription(&self) -> Subscription<Message> {
        if !self.watches_review_requests() {
            return Subscription::none();
        }
        cosmic::iced::time::every(review_interval(
            self.refresh_ui.watching(),
            crate::daemon_health::current().unavailable(),
        ))
        .map(|_| Message::ReviewRequests(Action::Tick))
    }

    /// The interval timer restarts at its full length when focus returns, so
    /// whatever fell due while the window ticked slowly is read now instead.
    pub(super) fn review_requests_focus_regained(&mut self) -> Task<Message> {
        if !self.watches_review_requests() {
            return Task::none();
        }
        self.update_review_requests(Action::Tick)
    }

    /// When GitHub last confirmed review requests for `project`'s watched
    /// repository (Unix ms), independent of pull request listing reads.
    pub(in crate::app) fn review_requests_confirmed_at(&self, project: ProjectId) -> Option<u64> {
        let watch = self.repository_load.review_watches.get(&project)?;
        self.refresh_ui
            .review_requests
            .snapshots()
            .find(|(key, _)| key.same_repository(&watch.repository))
            .and_then(|(_, snapshot)| snapshot.confirmed_at_unix_ms)
    }

    /// The device checkout that reads each watched repository's review
    /// requests: the main one of the first project of it that can be reached.
    pub(super) fn device_review_checkouts(&self) -> HashMap<GitHubRepoKey, PathBuf> {
        let mut checkouts = HashMap::new();
        for project in self.sidebar_model.projects.iter() {
            if project.unreachable.is_none()
                && let Some(watch) = self.repository_load.review_watches.get(&project.id)
            {
                checkouts
                    .entry(watch.repository.clone())
                    .or_insert_with(|| project.primary_worktree().to_path_buf());
            }
        }
        checkouts
    }

    pub(super) fn update_review_requests(&mut self, action: Action) -> Task<Message> {
        if crate::device::is_remote() {
            // A device that is away is asked nothing until it is back.
            let checkouts = if crate::daemon_health::current().unavailable() {
                HashMap::new()
            } else {
                self.device_review_checkouts()
            };
            self.refresh_ui
                .review_requests
                .read_on_device(checkouts, |checkout| {
                    let review = cagents_source_control::DeviceReview::new(checkout);
                    let scope = review.scope().to_owned();
                    (Arc::new(review), scope)
                });
        }
        let revision = self.refresh_ui.review_requests.revision();
        let task = self
            .refresh_ui
            .review_requests
            .update_observing(
                action,
                self.repository_load
                    .review_watches
                    .values()
                    .map(|watch| watch.repository.clone()),
                crate::notifications::Application::Cagents,
            )
            .map(Message::ReviewRequests)
            .map(cosmic::Action::App);
        let revised = self.refresh_ui.review_requests.revision() != revision;
        let requests = if crate::daemon_health::current().unavailable() {
            Vec::new()
        } else {
            self.refresh_ui.review_requests.take_observed()
        };
        let report = if requests.is_empty()
            || !self.settings.notifications.enabled
            || !self.settings.notifications.review_requests
        {
            Task::none()
        } else {
            iced::Task::perform(
                crate::notifications::review::report(
                    crate::notifications::review::StampedRequests {
                        destination: crate::notifications::Destination {
                            application: crate::notifications::Application::Cagents,
                            window: instance::window_slot().into(),
                        },
                        requests,
                    },
                ),
                |result| Message::NotificationUi(notification_ui::Action::ReviewsReported(result)),
            )
            .map(cosmic::Action::App)
        };
        let (watches, requests) = (
            &self.repository_load.review_watches,
            &self.refresh_ui.review_requests,
        );
        let snapshot = |project: ProjectId| {
            watches.get(&project).and_then(|watch| {
                requests
                    .snapshots()
                    .find(|(key, _)| key.same_repository(&watch.repository))
                    .map(|(key, snapshot)| (key, snapshot.as_ref()))
            })
        };
        // Writing through the shared project list copies it and renews its
        // revision, which redraws the sidebar, so a read that changed no
        // row's flags leaves it alone.
        if self
            .sidebar_model
            .projects
            .iter()
            .any(|project| project.review_requests_differ(snapshot(project.id)))
        {
            for project in &mut self.sidebar_model.projects {
                project.apply_review_requests(snapshot(project.id));
            }
        }
        for runtime in self.cards.values_mut() {
            if let CardRuntime::PullRequests(pane) = runtime {
                pane.review
                    .sync_review_requests(self.refresh_ui.review_requests.snapshots());
            }
        }
        // The review an alert's focus target names comes from the monitor's
        // snapshots alone; most ticks leave them as they were.
        if revised {
            self.review_alert_focus_changed();
        }
        Task::batch([task, report])
    }
}

#[cfg(test)]
impl Cagents {
    /// Completes the monitor's next read as GitHub naming `requested` as the
    /// pull requests awaiting the viewer's review.
    pub(super) fn complete_review_read_for_test(&mut self, requested: &[u64]) {
        use crate::github::review_requests::{Current, Entry, Page, Viewer, scan::Work};
        self.refresh_ui.review_requests.make_due_for_test();
        drop(self.update_review_requests(Action::Tick));
        let (repository, generation) = self
            .refresh_ui
            .review_requests
            .in_flight_for_test()
            .cloned()
            .expect("a review read started");
        let entries = requested
            .iter()
            .map(|&number| Entry {
                number,
                title: format!("Pull request {number}"),
                url: format!(
                    "https://{}/{}/{}/pull/{number}",
                    repository.host, repository.owner, repository.name
                )
                .parse()
                .unwrap(),
                author: None,
                is_draft: false,
                viewer_latest_review_request: Some(Current {
                    id: format!("request-{number}"),
                    as_code_owner: false,
                    requested_reviewer: None,
                }),
            })
            .collect();
        let mut scan = crate::github::review_requests::scan::Scan::default();
        scan.page(
            &Work::Page { cursor: None },
            Page {
                viewer: Viewer {
                    id: "viewer".into(),
                    login: "viewer".into(),
                },
                entries,
                next_cursor: None,
            },
        )
        .unwrap();
        let now = crate::github::polling::now();
        drop(self.update_review_requests(Action::SharedLoaded {
            repository,
            generation,
            result: Ok(Box::new(
                crate::github::review_requests::shared::PollResult {
                    scan,
                    error: None,
                    due: now + 60,
                    observation: (uuid::Uuid::new_v4().to_string(), 1),
                    observation_floor: 0,
                    census: None,
                    confirmed_at_unix_ms: Some(now.saturating_mul(1_000)),
                    observed: vec![crate::github::review_requests::shared::Observation {
                        revision: 1,
                        at: now,
                        viewer: "viewer".into(),
                        requests: requested
                            .iter()
                            .map(|&number| (number, format!("request-{number}")))
                            .collect(),
                    }],
                },
            )),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::repository::{
        CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput, RemoteRecord,
    };

    fn remote(name: &str, url: &str) -> RemoteRecord {
        RemoteRecord {
            name: name.into(),
            fetch_url: Some(url.into()),
            push_url: None,
            gh_resolved: None,
        }
    }

    fn binding(remotes: &[RemoteRecord], resolved: Option<&GitHubRepoKey>) -> RepositoryBinding {
        let mut binding = RepositoryBinding::from_remotes(Path::new("/repo"), remotes);
        binding.resolved = resolved.map(|key| ResolvedRepository {
            key: key.clone(),
            authenticated: true,
        });
        binding
    }

    fn failed() -> GitHubAvailability {
        GitHubAvailability::Failed {
            detail: "GitHub read unavailable".into(),
        }
    }

    fn watching_one_repository() -> Cagents {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let key = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let availability = GitHubAvailability::Ready {
            repository_key: key.clone(),
            pull_requests: Vec::new(),
            read: None,
        };
        app.update_review_binding(
            project,
            &availability,
            Some(binding(
                &[remote("origin", "https://github.com/owner/repo")],
                Some(&key),
            )),
        );
        app.repository_load
            .github_availability
            .insert(project, availability);
        let row = sidebar::SidebarPullRequest::new(
            project,
            7,
            "Pull request 7".into(),
            "https://github.com/owner/repo/pull/7".parse().unwrap(),
            "feature".into(),
            None,
            false,
            sidebar::CheckStatus::Unknown,
        );
        let worktree = SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            "/repo/feature".into(),
            Some("feature".into()),
        );
        let mut project = SidebarProject::new(
            project,
            crate::repository::RepositoryId::new(),
            "repo".into(),
            "/repo".into(),
            vec![worktree],
            vec![row.clone()],
        );
        project.worktrees[0].set_pull_request(row);
        app.sidebar_model.projects.push(project);
        app
    }

    #[test]
    fn review_watch_outlives_transient_sidebar_failures_until_the_repository_changes() {
        let mut app = watching_one_repository();
        let project = app.sidebar_model.projects[0].id;
        app.repository_load.generations.insert(project, 1);
        app.complete_review_read_for_test(&[7]);
        let original = app
            .refresh_ui
            .review_requests
            .snapshots()
            .next()
            .unwrap()
            .0
            .clone();

        let origin = remote("origin", "https://github.com/owner/repo");
        let unrelated = remote("upstream", "https://github.com/other/upstream");
        for (availability, remotes) in [
            (failed(), vec![origin.clone()]),
            (
                GitHubAvailability::RateLimited {
                    limit: crate::github::polling::RateLimit::secondary(
                        crate::github::polling::now() + 60,
                    ),
                },
                vec![origin.clone(), unrelated],
            ),
            (failed(), vec![origin.clone()]),
        ] {
            drop(app.update_git(git_ui::Action::Remote {
                project,
                generation: 1,
                result: Ok(git_ui::RemoteRead {
                    availability,
                    archived: Default::default(),
                    binding: Some(Box::new(binding(&remotes, None))),
                }),
            }));
            assert!(!app.sidebar_model.projects[0].github_ready);
            assert!(app.watches_review_requests());
            assert!(
                app.refresh_ui
                    .review_requests
                    .snapshots()
                    .any(|(key, snapshot)| *key == original && snapshot.requested.contains_key(&7))
            );
        }

        let replacement = GitHubRepoKey::new("github.com", None, "owner", "replacement").unwrap();
        drop(app.update_git(git_ui::Action::Remote {
            project,
            generation: 1,
            result: Ok(git_ui::RemoteRead {
                availability: GitHubAvailability::Ready {
                    repository_key: replacement.clone(),
                    pull_requests: Vec::new(),
                    read: None,
                },
                archived: Default::default(),
                binding: Some(Box::new(binding(
                    &[remote("origin", "https://github.com/owner/replacement")],
                    Some(&replacement),
                ))),
            }),
        }));
        assert!(
            app.refresh_ui
                .review_requests
                .snapshots()
                .all(|(key, _)| *key != original)
        );
        assert_eq!(
            app.repository_load.review_watches[&project].repository,
            replacement
        );

        drop(app.update_git(git_ui::Action::Remote {
            project,
            generation: 1,
            result: Ok(git_ui::RemoteRead {
                availability: GitHubAvailability::Failed {
                    detail: "could not resolve the new remote".into(),
                },
                archived: Default::default(),
                binding: Some(Box::new(binding(&[origin], None))),
            }),
        }));
        assert!(!app.watches_review_requests());
        assert!(app.refresh_ui.review_requests.snapshots().next().is_none());
    }

    #[test]
    fn a_confirmed_alias_survives_unrelated_removal_and_rename_during_an_outage() {
        let mut app = watching_one_repository();
        let project = app.sidebar_model.projects[0].id;
        let repository = app.repository_load.review_watches[&project]
            .repository
            .clone();
        let alias = remote("origin", "git@work-alias.example:owner/repo.git");
        let unrelated = remote("upstream", "https://github.com/other/upstream");
        let ready = app.repository_load.github_availability[&project].clone();
        let original_remotes = [alias.clone(), unrelated.clone()];
        let mut renamed = alias.clone();
        renamed.name = "work".into();
        for (availability, remotes) in [
            (failed(), vec![alias]),
            (failed(), vec![renamed.clone(), unrelated.clone()]),
            // gh can miss the remaining alias at the association check.
            (GitHubAvailability::NotAssociated, vec![renamed]),
        ] {
            app.update_review_binding(
                project,
                &ready,
                Some(binding(&original_remotes, Some(&repository))),
            );
            app.update_review_binding(project, &availability, Some(binding(&remotes, None)));
            assert_eq!(
                app.repository_load.review_watches[&project].repository,
                repository
            );
        }
        app.update_review_binding(project, &failed(), Some(binding(&[unrelated], None)));
        assert!(!app.watches_review_requests());
    }

    /// A fork's pull requests are its parent's, which only gh can say. A
    /// refresh that fails doesn't send them back to the fork, and what the
    /// remotes name stands in only until gh has answered, for a project that
    /// is still open.
    #[test]
    fn the_repository_gh_resolved_outlives_a_failed_refresh() {
        let mut app = watching_one_repository();
        let project = app.sidebar_model.projects[0].id;
        let parent = app.repository_load.review_watches[&project]
            .repository
            .clone();
        let fork = GitHubRepoKey::new("github.com", None, "contributor", "repo").unwrap();
        let origin = [remote("origin", "https://github.com/contributor/repo")];
        let ready = app.repository_load.github_availability[&project].clone();
        app.update_review_binding(project, &ready, Some(binding(&origin, Some(&parent))));
        for availability in [ready, failed()] {
            app.update_review_binding(project, &availability, Some(binding(&origin, None)));
            app.repository_load
                .github_availability
                .insert(project, availability);
            assert_eq!(app.repository_load.read_repository(project), Some(&parent));
        }

        let opening = ProjectId::new();
        let load = &mut app.repository_load;
        load.identify(opening, fork.clone());
        assert_eq!(load.read_repository(opening), None);
        load.next_generation(opening);
        load.identify(opening, fork.clone());
        assert_eq!(load.read_repository(opening), Some(&fork));
        load.identify(opening, parent);
        assert_eq!(load.read_repository(opening), Some(&fork));
    }

    #[test]
    fn loss_of_association_with_a_known_host_retires_its_watch() {
        let mut app = watching_one_repository();
        let project = app.sidebar_model.projects[0].id;
        let key = GitHubRepoKey::new("git.enterprise.example", None, "owner", "repo").unwrap();
        let remotes = [remote(
            "origin",
            "https://git.enterprise.example/owner/repo",
        )];
        app.update_review_binding(project, &failed(), Some(binding(&remotes, Some(&key))));
        assert_eq!(app.repository_load.review_watches[&project].repository, key);

        app.update_review_binding(
            project,
            &GitHubAvailability::NotAssociated,
            Some(binding(&remotes, None)),
        );
        assert!(!app.watches_review_requests());
    }

    #[test]
    fn an_unresolved_default_change_can_revoke_a_watch_with_the_same_fetch_urls() {
        let mut app = watching_one_repository();
        let project = app.sidebar_model.projects[0].id;
        let repository = app.repository_load.review_watches[&project]
            .repository
            .clone();
        let ready = app.repository_load.github_availability[&project].clone();
        for (url, origin_default, upstream_default) in [
            ("https://github.com/owner/repo", None, Some("base")),
            ("work://owner/repo", Some("other/upstream"), None),
        ] {
            let mut origin = remote("origin", url);
            let mut upstream = remote("upstream", "https://github.com/other/upstream");
            origin.gh_resolved = Some("base".into());
            app.update_review_binding(
                project,
                &ready,
                Some(binding(
                    &[origin.clone(), upstream.clone()],
                    Some(&repository),
                )),
            );

            origin.gh_resolved = origin_default.map(str::to_owned);
            upstream.gh_resolved = upstream_default.map(str::to_owned);
            app.update_review_binding(project, &failed(), Some(binding(&[origin, upstream], None)));
            assert!(!app.watches_review_requests());
        }
    }

    #[test]
    fn a_default_for_a_parent_without_a_fetch_url_survives_an_unrelated_remote_edit() {
        let mut app = watching_one_repository();
        let project = app.sidebar_model.projects[0].id;
        let repository = app.repository_load.review_watches[&project]
            .repository
            .clone();
        let mut fork = remote("origin", "https://github.com/contributor/fork");
        let unrelated = remote("upstream", "https://github.com/other/upstream");
        let ready = app.repository_load.github_availability[&project].clone();
        fork.gh_resolved = Some("owner/repo".into());
        app.update_review_binding(
            project,
            &ready,
            Some(binding(&[fork.clone(), unrelated], Some(&repository))),
        );
        fork.name = "fork".into();
        app.update_review_binding(project, &failed(), Some(binding(&[fork.clone()], None)));
        assert_eq!(
            app.repository_load.review_watches[&project].repository,
            repository
        );

        fork.gh_resolved = None;
        app.update_review_binding(project, &failed(), Some(binding(&[fork], None)));
        assert!(!app.watches_review_requests());
    }

    #[derive(Clone, Copy)]
    enum RefreshFailure {
        AuthProbe,
        SidebarListing,
        AuthLostDuringListing,
    }

    impl ProcessExecutor for RefreshFailure {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let output = |code, stdout: &str| {
                Ok(ProcessOutput {
                    success: code == 0,
                    exit_code: Some(code),
                    signal: None,
                    stdout: stdout.as_bytes().to_vec(),
                    stderr: Vec::new(),
                })
            };
            let args = &command.arguments;
            match args[0].to_str().unwrap() {
                "repo" => output(
                    0,
                    r#"{"nameWithOwner":"binding-test/replacement","url":"https://github.com/binding-test/replacement"}"#,
                ),
                "auth" if !matches!(self, Self::AuthProbe) => output(
                    0,
                    r#"{"hosts":{"github.com":[{"active":true,"host":"github.com","login":"fixture","state":"success","scopes":""}]}}"#,
                ),
                "auth" => output(1, "gh auth status failed"),
                "api"
                    if args
                        .iter()
                        .any(|arg| arg.to_string_lossy().contains("SidebarPullRequests")) =>
                {
                    match self {
                        Self::AuthProbe => panic!("listing after a failed auth probe"),
                        Self::SidebarListing => output(0, r#"{"data":{"repository":null}}"#),
                        Self::AuthLostDuringListing => output(4, "authentication required"),
                    }
                }
                "api"
                    if args.iter().any(|arg| {
                        arg.to_string_lossy()
                            .starts_with("repos/binding-test/replacement/issues?")
                    }) =>
                {
                    output(1, "HTTP/2.0 502 Bad Gateway\r\n\r\n{}")
                }
                _ => panic!("unexpected GitHub read: {args:?}"),
            }
        }
    }

    #[test]
    fn an_authenticated_replacement_starts_polling_even_when_its_sidebar_listing_fails() {
        let checkout = tempfile::tempdir().unwrap();
        for args in [
            &["init"][..],
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/binding-test/replacement",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .current_dir(checkout.path())
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
        let cancellation = CancellationToken::new();
        let repository = RepositoryService::system("git")
            .discover(checkout.path(), &cancellation)
            .unwrap();
        let replacement =
            GitHubRepoKey::new("github.com", None, "binding-test", "replacement").unwrap();

        for failure in [
            RefreshFailure::AuthProbe,
            RefreshFailure::SidebarListing,
            RefreshFailure::AuthLostDuringListing,
        ] {
            let mut app = watching_one_repository();
            let project = app.sidebar_model.projects[0].id;
            app.repository_load.generations.insert(project, 1);
            app.complete_review_read_for_test(&[7]);
            let github = GitHubService::new("gh", Arc::new(failure));
            // Fake auth failures must not pause other fixtures' GitHub polling.
            let (availability, binding) =
                crate::github::polling::with_scope("review-binding-replacement-fixture", || {
                    load_repository_github(&repository, &github, false, &cancellation)
                });
            assert!(availability.repository_key().is_none());
            match failure {
                RefreshFailure::AuthProbe => {
                    assert!(matches!(availability, GitHubAvailability::Failed { .. }))
                }
                RefreshFailure::SidebarListing => assert!(
                    matches!(&availability, GitHubAvailability::Failed { detail } if detail == "GitHub returned no sidebar pull requests"),
                    "{availability:?}"
                ),
                RefreshFailure::AuthLostDuringListing => {
                    assert!(matches!(availability, GitHubAvailability::Unauthenticated))
                }
            }
            drop(app.update_git(git_ui::Action::Remote {
                project,
                generation: 1,
                result: Ok(git_ui::RemoteRead {
                    availability,
                    archived: Default::default(),
                    binding: binding.map(Box::new),
                }),
            }));
            assert!(!app.sidebar_model.projects[0].github_ready);
            assert!(
                app.repository_load.github_availability[&project]
                    .repository_key()
                    .is_none()
            );

            if matches!(failure, RefreshFailure::SidebarListing) {
                assert_eq!(
                    app.repository_load.review_watches[&project].repository,
                    replacement
                );
                app.complete_review_read_for_test(&[7]);
                let (key, snapshot) = app.refresh_ui.review_requests.snapshots().next().unwrap();
                assert_eq!(key, &replacement);
                assert!(snapshot.requested.contains_key(&7));
                let row = &app.sidebar_model.projects[0];
                assert!(!row.display_pull_requests()[0].needs_review);
                assert!(!row.worktrees[0].pull_request().unwrap().needs_review);
            } else {
                assert!(!app.watches_review_requests());
                assert!(app.refresh_ui.review_requests.snapshots().next().is_none());
            }
        }
    }

    #[test]
    fn an_identical_completed_read_leaves_projects_and_presence_alone() {
        let mut app = watching_one_repository();
        app.complete_review_read_for_test(&[7]);
        let project = &app.sidebar_model.projects[0];
        assert!(project.pull_requests[0].needs_review);
        assert!(project.worktrees[0].pull_request().unwrap().needs_review);
        assert!(
            app.notification_ui
                .take_pending_presence_for_test()
                .is_some()
        );

        let snapshot = |app: &Cagents| {
            let (_, snapshot) = app
                .refresh_ui
                .review_requests
                .snapshots()
                .next()
                .expect("the watched repository's snapshot");
            Arc::clone(snapshot)
        };
        // A worktree's row is replaced whole, so a rewrite of it, even with
        // equal contents, shows up as a new title allocation.
        let worktree_row = |app: &Cagents| {
            app.sidebar_model.projects[0].worktrees[0]
                .pull_request()
                .expect("the worktree's pull request")
                .title
                .as_ptr()
        };
        let projects = app.sidebar_model.projects.clone();
        let sidebar_revision = sidebar::SharedRevisioned::revision(&app.sidebar_model.projects);
        let revision = app.refresh_ui.review_requests.revision();
        let shown = snapshot(&app);
        let row = worktree_row(&app);
        app.complete_review_read_for_test(&[7]);
        assert_eq!(app.refresh_ui.review_requests.revision(), revision);
        assert!(
            Arc::ptr_eq(&snapshot(&app), &shown),
            "a read that found the same requests keeps the snapshot every view shares"
        );
        assert_eq!(worktree_row(&app), row, "the worktree's row is not rebuilt");
        assert_eq!(
            sidebar::SharedRevisioned::revision(&app.sidebar_model.projects),
            sidebar_revision,
            "nor is the sidebar's project list written, which would redraw it"
        );
        assert_eq!(app.sidebar_model.projects, projects);
        assert!(
            app.notification_ui
                .take_pending_presence_for_test()
                .is_none(),
            "a read that found nothing new is not republished"
        );

        app.complete_review_read_for_test(&[]);
        assert!(!app.sidebar_model.projects[0].pull_requests[0].needs_review);
        assert!(
            app.notification_ui
                .take_pending_presence_for_test()
                .is_some()
        );
    }

    /// How the runtime tells subscriptions apart: a timer whose interval
    /// changes hashes differently, and is restarted at the new interval.
    fn recipe_identities(subscription: Subscription<Message>) -> Vec<u64> {
        use cosmic::iced::advanced::subscription::{Hasher, Recipe, into_recipes};
        use std::hash::Hasher as _;
        into_recipes(subscription)
            .iter()
            .map(|recipe| {
                let mut hasher = Hasher::default();
                Recipe::hash(&**recipe, &mut hasher);
                hasher.finish()
            })
            .collect()
    }

    #[test]
    fn an_unfocused_window_backs_off_even_when_the_daemon_is_healthy() {
        assert_eq!(review_interval(true, false), Duration::from_secs(10));
        assert_eq!(review_interval(true, true), Duration::from_secs(30));
        assert_eq!(review_interval(false, false), Duration::from_secs(120));
        assert_eq!(review_interval(false, true), Duration::from_secs(120));

        // The shell's timer follows its own window focus. Daemon health is
        // process-wide and other tests may move it, which only ever changes
        // the focused interval, so only the unfocused timer is compared with
        // itself.
        let mut app = watching_one_repository();
        app.refresh_ui.focused = false;
        let background = recipe_identities(app.review_request_subscription());
        assert_eq!(background.len(), 1);
        app.refresh_ui.focused = true;
        let focused = recipe_identities(app.review_request_subscription());
        assert_eq!(focused.len(), 1);
        assert_ne!(focused, background, "focus changes the review timer");
        app.refresh_ui.focused = false;
        assert_eq!(
            recipe_identities(app.review_request_subscription()),
            background,
            "losing focus again returns to the same background timer"
        );
    }

    #[test]
    fn a_tick_that_changes_nothing_does_not_republish_review_presence() {
        let mut app = watching_one_repository();
        drop(app.update_review_requests(Action::Tick));
        assert!(
            app.refresh_ui
                .review_requests
                .in_flight_for_test()
                .is_some()
        );
        assert!(
            app.notification_ui
                .take_pending_presence_for_test()
                .is_some(),
            "a newly watched repository can change what a focused review names"
        );
        for _ in 0..3 {
            drop(app.update_review_requests(Action::Tick));
        }
        assert!(
            app.notification_ui
                .take_pending_presence_for_test()
                .is_none()
        );
    }

    #[test]
    fn regaining_focus_looks_for_review_requests_at_once() {
        let mut app = watching_one_repository();
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        app.refresh_ui.focused = true;
        for (window, focused) in [(window::Id::unique(), true), (main, true), (main, false)] {
            drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
                window, focused,
            ))));
            assert!(
                app.refresh_ui
                    .review_requests
                    .in_flight_for_test()
                    .is_none(),
                "only regaining focus starts a read"
            );
        }
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, true))));
        assert!(
            app.refresh_ui
                .review_requests
                .in_flight_for_test()
                .is_some()
        );
    }
}
