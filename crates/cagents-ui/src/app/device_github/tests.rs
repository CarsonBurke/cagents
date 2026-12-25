use super::*;
use crate::sidebar::GitHubOffer;

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn key() -> GitHubRepoKey {
    GitHubRepoKey::new("github.com", None, "o", "r").unwrap()
}

/// An open pull request of `branch` at [`HEAD`], from the repository the
/// device's checkouts push to.
fn pull_request(number: u64, branch: &str) -> crate::github::PullRequest {
    let mut pull_request = crate::github::fixture_pull_request(number);
    pull_request.head_ref_name = branch.into();
    pull_request.head_ref_oid = HEAD.into();
    pull_request.head_repository = Some(crate::github::GitHubHeadRepository { name: "r".into() });
    pull_request.head_repository_owner = Some(crate::github::GitHubActor {
        login: "o".into(),
        name: None,
        is_bot: false,
    });
    pull_request
}

struct Device {
    app: Cagents,
    project_id: ProjectId,
    main: PathBuf,
    linked: PathBuf,
}

impl Device {
    /// A window showing a device project with a main checkout and one on
    /// `feat/reporting`, as the device listed them, read once.
    fn new() -> Self {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let main = PathBuf::from("/srv/device-only/demo");
        let linked = main.join(".worktrees/reporting");
        let project_id = ProjectId::new();
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project_id,
            RepositoryId(project_id.as_uuid()),
            "demo".into(),
            main.join(".git"),
            Vec::new(),
            Vec::new(),
        )];
        let mut device = Self {
            app,
            project_id,
            main,
            linked,
        };
        device.load(1);
        device
    }

    /// The device's checkout read numbered `generation`.
    fn load(&mut self, generation: u64) {
        let row = |path: &Path, branch: &str| crate::device_service::NavigationWorktree {
            path: path.to_path_buf(),
            branch: Some(format!("refs/heads/{branch}")),
            head_oid: Some(HEAD.into()),
            ..Default::default()
        };
        self.app
            .repository_load
            .generations
            .insert(self.project_id, generation);
        drop(self.app.device_project_loaded(
            self.project_id,
            generation,
            Ok(crate::device_service::Navigation {
                repository: self.main.join(".git"),
                worktrees: vec![row(&self.main, "main"), row(&self.linked, "feat/reporting")],
            }),
        ));
    }

    fn read(&mut self, result: Result<GitHubRead, ReaderError>) {
        drop(self.app.device_github_read(self.project_id, result));
    }

    fn project(&self) -> &SidebarProject {
        self.app.sidebar_model.project(self.project_id).unwrap()
    }

    fn badge(&self, path: &Path) -> Option<u64> {
        self.project()
            .worktrees
            .iter()
            .find(|row| row.path == path)
            .and_then(|row| row.pull_request())
            .map(|pr| pr.number)
    }

    fn reading(&self) -> bool {
        self.app.device_github.projects[&self.project_id].reading
    }
}

fn ready(pull_requests: Vec<crate::github::PullRequest>) -> Result<GitHubRead, ReaderError> {
    let linked = PathBuf::from("/srv/device-only/demo/.worktrees/reporting");
    Ok(GitHubRead {
        availability: GitHubAvailability::Ready {
            repository_key: key(),
            pull_requests: pull_requests
                .into_iter()
                .map(|pr| {
                    let checks = pr.check_summaries();
                    (pr, checks)
                })
                .collect(),
            read: None,
        },
        head_repositories: vec![("/srv/device-only/demo".into(), key()), (linked, key())],
        remotes: None,
    })
}

/// The device's gh lists the project's pull requests, which the sidebar
/// shows with the checkout each heads, and a later read of the checkouts
/// keeps the badge rather than blanking it until GitHub answers again.
#[test]
fn a_device_checkout_shows_its_pull_request_through_reloads() {
    let mut device = Device::new();
    assert!(device.reading(), "a project's load asks the device's gh");
    assert!(!device.project().github_ready);

    device.read(ready(vec![pull_request(7, "feat/reporting")]));
    assert!(!device.reading());
    assert!(device.project().github_ready);
    assert_eq!(device.project().display_pull_requests().len(), 1);
    assert_eq!(device.badge(&device.linked.clone()), Some(7));
    assert_eq!(device.badge(&device.main.clone()), None);
    assert_eq!(
        device
            .app
            .repository_load
            .github_availability
            .get(&device.project_id)
            .and_then(GitHubAvailability::repository_key),
        Some(&key())
    );

    device.load(2);
    assert_eq!(device.badge(&device.linked.clone()), Some(7), "kept");
    assert!(device.reading(), "and read again");

    // A pull request closed on GitHub leaves the list on the next read.
    device.read(ready(Vec::new()));
    assert_eq!(device.badge(&device.linked.clone()), None);
    assert!(device.project().display_pull_requests().is_empty());
}

/// A read that is already under way is not started again, and one asked for
/// meanwhile, as after creating a pull request, follows it.
#[test]
fn a_device_read_asked_for_while_reading_follows_it() {
    let mut device = Device::new();
    assert!(device.reading());
    drop(device.app.read_device_github(device.project_id, true));
    assert!(!device.app.device_github.projects[&device.project_id].again);
    drop(device.app.read_device_github(device.project_id, false));
    assert!(device.app.device_github.projects[&device.project_id].again);
    device.read(ready(Vec::new()));
    assert!(device.reading(), "read again");
    assert!(!device.app.device_github.projects[&device.project_id].again);
}

/// A device whose cagents predates the request says to update it, in the
/// project's GitHub status and when a GitHub command is chosen, and isn't
/// asked again on every read.
#[test]
fn an_older_device_says_to_update_it() {
    let mut device = Device::new();
    device.read(ready(vec![pull_request(7, "feat/reporting")]));
    drop(device.app.read_device_github(device.project_id, false));
    device.read(Err(ReaderError::Other(format!(
        "{}: unknown variant `GitHub`",
        cagents_source_control::UNREADABLE_REQUEST
    ))));
    let status = device.project().github_status.clone();
    assert!(
        status.contains("older cagents") && status.contains("Update"),
        "{status}"
    );
    assert!(!device.project().github_ready);
    assert_eq!(
        device.project().github_offer(),
        GitHubOffer::Refused("Update cagents to open pull requests from here.")
    );
    assert_eq!(device.badge(&device.linked.clone()), None);
    assert!(
        !device
            .app
            .repository_load
            .github_availability
            .contains_key(&device.project_id)
    );

    device.load(2);
    assert!(!device.reading(), "not asked again");

    drop(device.app.open_device_github(device.project_id));
    let shown = device
        .app
        .status
        .as_ref()
        .map(|notice| notice.message.clone())
        .unwrap_or_default();
    assert_eq!(shown, status);

    // Refreshing the project asks again, as after updating the device.
    device
        .app
        .sidebar_model
        .projects
        .iter_mut()
        .for_each(|project| project.reloading = true);
    device.load(3);
    assert!(device.reading(), "asked again");
    device.read(ready(Vec::new()));
    assert_eq!(device.project().github_offer(), GitHubOffer::Ready);
}

/// Any other failure is GitHub's, shown as a local window shows it.
#[test]
fn a_device_read_failure_is_shown_as_github_unavailable() {
    let mut device = Device::new();
    device.read(Err(ReaderError::Other(
        "gh: dial tcp 192.0.2.1:443: connect: connection refused".into(),
    )));
    let reason = "Could not connect to GitHub. Check your connection and try again.";
    assert_eq!(
        device.project().github_offer(),
        GitHubOffer::Refused(reason)
    );
    assert_eq!(device.project().github_status, reason);
    drop(device.app.open_device_github(device.project_id));
    let shown = device
        .app
        .status
        .as_ref()
        .map(|notice| notice.message.clone())
        .unwrap_or_default();
    assert!(shown.contains("connection refused"), "{shown}");
}

/// A checkout with no pull request opens this window's Create pull request
/// dialog for its branch, which the device's gh then carries out.
#[test]
fn a_checkout_without_a_pull_request_opens_the_create_dialog() {
    let mut device = Device::new();
    device.read(ready(Vec::new()));
    let worktree_id = device
        .project()
        .worktrees
        .iter()
        .find(|row| row.path == device.linked)
        .unwrap()
        .id;
    drop(
        device
            .app
            .route_device_sidebar_action(device_ui::SidebarRoute::PullRequest {
                project_id: device.project_id,
                worktree_id: Some(worktree_id),
            }),
    );
    let dialog = device.app.dialogs.pull_request.as_ref().expect("dialog");
    assert_eq!(dialog.repository, key());
    assert_eq!(dialog.worktree.as_deref(), Some(device.linked.as_path()));
    assert_eq!(dialog.head, "feat/reporting");
}

impl Device {
    /// Whether the last read asked the device's gh only for what changed.
    fn revalidated(&self) -> bool {
        match &self.app.device_github.projects[&self.project_id].sent {
            Some(RepositoryRequest::GitHub { revalidate, .. }) => *revalidate,
            other => panic!("no GitHub read was sent: {other:?}"),
        }
    }

    fn refresh(&mut self, generation: u64) {
        self.app
            .sidebar_model
            .projects
            .iter_mut()
            .for_each(|project| project.reloading = true);
        self.load(generation);
    }
}

/// A reload asks the device's gh only whether anything changed, whatever
/// GitHub last said, so a project GitHub failed for doesn't cost a full
/// listing every minute; a refresh someone asked for reads it all.
#[test]
fn a_device_reload_asks_only_what_changed_whatever_github_said() {
    let mut device = Device::new();
    assert!(device.revalidated(), "not yet read");
    device.read(Err(ReaderError::Other("gh: connection refused".into())));
    device.load(2);
    assert!(device.revalidated(), "after a failure");
    device.read(Ok(GitHubRead {
        availability: GitHubAvailability::Unauthenticated,
        head_repositories: Vec::new(),
        remotes: None,
    }));
    device.load(3);
    assert!(device.revalidated(), "signed out");
    device.read(ready(Vec::new()));
    device.refresh(4);
    assert!(!device.revalidated(), "a refresh reads everything");
}

/// A device GitHub has rate limited isn't asked again until the limit
/// resets.
#[test]
fn a_rate_limited_device_is_asked_again_only_after_the_reset() {
    let limited = |retry_at| {
        Ok(GitHubRead {
            availability: GitHubAvailability::RateLimited {
                limit: crate::github::polling::RateLimit::secondary(retry_at),
            },
            head_repositories: Vec::new(),
            remotes: None,
        })
    };
    let now = crate::github::polling::now();
    let mut device = Device::new();
    device.read(limited(now + 120));
    device.load(2);
    assert!(!device.reading(), "limited");
    device.refresh(3);
    assert!(!device.reading(), "not even when refreshed");

    device.read(limited(now.saturating_sub(1)));
    device.load(4);
    assert!(device.reading(), "reset");
}

/// The device's gh creates a pull request in the dialog's checkout, or the
/// project's main one, and a project that left the window says so rather
/// than asking the device about no checkout at all.
#[test]
fn a_device_pull_request_is_created_in_a_checkout_of_an_open_project() {
    let device = Device::new();
    let app = &device.app;
    assert_eq!(
        app.device_pull_request_worktree(device.project_id, Some(&device.linked)),
        Ok(device.linked.clone())
    );
    assert_eq!(
        app.device_pull_request_worktree(device.project_id, None),
        Ok(device.main.clone())
    );
    assert_eq!(
        app.device_pull_request_worktree(ProjectId::new(), None),
        Err(PROJECT_CLOSED)
    );
}

/// A project closed while its device was being read forgets the read, and
/// the answer, when it comes, changes nothing.
#[test]
fn a_device_read_of_a_closed_project_is_dropped() {
    let mut device = Device::new();
    assert!(device.reading());
    device.app.sidebar_model.projects.clear();
    device.app.device_github.forget(device.project_id);
    device.read(ready(vec![pull_request(7, "feat/reporting")]));
    assert!(
        !device
            .app
            .device_github
            .projects
            .contains_key(&device.project_id)
    );
    assert!(
        !device
            .app
            .repository_load
            .github_availability
            .contains_key(&device.project_id)
    );
}

/// A device that was too old is asked again ten minutes on, or at once
/// when it's updated from this window.
#[test]
fn an_older_device_is_asked_again_later_or_once_updated() {
    let older = || {
        Err(ReaderError::Other(format!(
            "{}: unknown variant `GitHub`",
            cagents_source_control::UNREADABLE_REQUEST
        )))
    };
    let mut device = Device::new();
    device.read(older());
    device.load(2);
    assert!(!device.reading());

    // Ten minutes on.
    let project = device
        .app
        .device_github
        .projects
        .get_mut(&device.project_id)
        .unwrap();
    let (_, at) = project.outdated.as_mut().unwrap();
    if let Some(earlier) = Instant::now().checked_sub(OUTDATED_FOR + Duration::from_secs(1)) {
        *at = earlier;
        device.load(3);
        assert!(device.reading(), "asked again");
        device.read(older());
    }

    device.load(4);
    assert!(!device.reading());
    drop(device.app.device_updated_github());
    assert!(device.reading(), "updated");
    assert!(
        device.app.device_github.projects[&device.project_id]
            .outdated
            .is_none()
    );
}

/// A device's answer to a pull request it was asked to create. When the
/// answer is lost, the device may have created it anyway, so the outcome is
/// unknown rather than a failure to try again.
#[test]
fn a_lost_device_answer_leaves_a_pull_requests_creation_unknown() {
    use crate::github::PullRequestCreationOutcome;

    let lost = device_creation(Err("The device didn't answer".into()), Some("lab"));
    match lost {
        Ok(PullRequestCreationOutcome::OutcomeUnknown { failure }) => {
            let shown = failure.to_string();
            assert!(shown.contains("lab didn't answer"), "{shown}");
            assert!(shown.contains("Check GitHub"), "{shown}");
        }
        other => panic!("{other:?}"),
    }

    let older = device_creation(
        Err(format!(
            "{}: unknown variant `CreatePullRequest`",
            cagents_source_control::UNREADABLE_REQUEST
        )),
        Some("lab"),
    )
    .unwrap_err();
    assert_eq!(
        older,
        PullRequestNotSent::DeviceOutdated(Some("lab".into()))
    );
    let advice = older.notice();
    assert!(
        advice.message.starts_with("lab has an older cagents"),
        "{}",
        advice.message
    );
    assert!(advice.message.contains("Update it"), "{}", advice.message);

    // An answer to some other request may still follow a pull request the
    // device created, so it is no reason to try again.
    let confused = device_creation(
        Ok(crate::repository::RepositoryReply::History(Vec::new())),
        Some("lab"),
    );
    assert!(matches!(
        confused,
        Ok(PullRequestCreationOutcome::OutcomeUnknown { .. })
    ));

    let refused = device_creation(
        Ok(crate::repository::RepositoryReply::PullRequestCreated(Err(
            "the title is empty".into(),
        ))),
        Some("lab"),
    );
    assert_eq!(
        refused.unwrap_err(),
        PullRequestNotSent::Refused("the title is empty".into())
    );
}

impl Device {
    /// The checkout row at `path`.
    fn worktree_id(&self, path: &Path) -> crate::model::WorktreeId {
        self.project()
            .worktrees
            .iter()
            .find(|row| row.path == path)
            .unwrap()
            .id
    }

    /// Opens links in a recording system browser, returning what it opens.
    fn record_links(&mut self) -> Arc<std::sync::Mutex<Vec<Url>>> {
        let opened = Arc::default();
        self.app.settings.link_open_destination = LinkOpenDestination::SystemDefault;
        self.app.system_url_opener =
            cagents_ui_kit::file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
        opened
    }

    /// Whether the window has said something containing each of `parts`,
    /// whether it's still to be reported or already shown.
    fn said(&self, parts: &[&str]) -> bool {
        let says = |message: &str| parts.iter().all(|part| message.contains(part));
        self.app
            .status
            .as_ref()
            .is_some_and(|notice| says(&notice.message))
            || self
                .app
                .notices
                .recent()
                .any(|entry| says(&entry.notice.message))
    }
}

/// Runs a task to its end, dropping the messages it sends back.
async fn run(task: Task<Message>) {
    use cosmic::iced::futures::StreamExt;
    if let Some(stream) = iced::runtime::task::into_stream(task) {
        stream.collect::<Vec<_>>().await;
    }
}

/// A checkout that has a pull request opens it, in the app or on GitHub as the
/// setting says, rather than offering to create another.
#[tokio::test]
async fn a_device_checkout_with_a_pull_request_opens_it() {
    let mut device = Device::new();
    device.read(ready(vec![pull_request(7, "feat/reporting")]));
    let opened = device.record_links();
    let linked = device.linked.clone();
    let url = device
        .project()
        .worktrees
        .iter()
        .find(|row| row.path == linked)
        .and_then(|row| row.pull_request())
        .map(|pr| pr.url.clone())
        .expect("the checkout's pull request");
    let open = |device: &mut Device| {
        let worktree_id = Some(device.worktree_id(&linked));
        device
            .app
            .route_device_sidebar_action(device_ui::SidebarRoute::PullRequest {
                project_id: device.project_id,
                worktree_id,
            })
    };

    drop(open(&mut device));
    let reviewed: Vec<_> = device
        .app
        .cards
        .values()
        .filter_map(|card| match card {
            CardRuntime::PullRequests(pane) => pane.review.target(),
            _ => None,
        })
        .map(|target| target.pull_request.number)
        .collect();
    assert_eq!(reviewed, [7]);
    assert!(opened.lock().unwrap().is_empty());

    device.app.settings.pull_request_open_target = crate::settings::PullRequestOpenTarget::Link;
    run(open(&mut device)).await;
    assert_eq!(*opened.lock().unwrap(), vec![url]);
    assert!(device.app.dialogs.pull_request.is_none());
}

/// Every checkout shows what it holds, and keeps showing it while the
/// project is read again.
#[test]
fn device_checkouts_show_their_changes_through_reloads() {
    use crate::repository::{DirtyState, TrackingState};

    let mut device = Device::new();
    let linked = device.linked.clone();
    let shown = |device: &Device, path: &Path| {
        let row = device
            .project()
            .worktrees
            .iter()
            .find(|row| row.path == path)
            .unwrap();
        (row.dirty.as_ref().map(|dirty| dirty.unstaged), row.ahead)
    };
    assert_eq!(shown(&device, &linked), (None, None));
    let status = StatusSnapshot {
        untracked_omitted: true,
        tracking: TrackingState::Compared {
            upstream: "origin/feat/reporting".into(),
            ahead: 2,
            behind: 0,
        },
        dirty: DirtyState {
            unstaged: 3,
            ..DirtyState::default()
        },
        ..StatusSnapshot::default()
    };
    drop(device.app.update(Message::DeviceStatusesRead {
        project_id: device.project_id,
        result: Ok(vec![
            (linked.clone(), status),
            ("/srv/device-only/removed".into(), StatusSnapshot::default()),
        ]),
    }));
    assert_eq!(shown(&device, &linked), (Some(3), Some(2)));
    device.load(2);
    assert_eq!(shown(&device, &linked), (Some(3), Some(2)));
    drop(device.app.update(Message::DeviceStatusesRead {
        project_id: device.project_id,
        result: Err("the connection closed".into()),
    }));
    assert_eq!(shown(&device, &linked), (Some(3), Some(2)));
}

/// A device project's repository opens on GitHub at the repository the
/// device's gh read; before it has been read, the window says so rather
/// than guessing. Its pull requests are reviewed in the window instead.
#[tokio::test]
async fn a_device_project_opens_its_repository_on_github() {
    let mut device = Device::new();
    let opened = device.record_links();
    let open = |device: &mut Device| {
        device
            .app
            .route_device_sidebar_action(device_ui::SidebarRoute::GitHub {
                project_id: device.project_id,
            })
    };

    run(open(&mut device)).await;
    assert!(opened.lock().unwrap().is_empty());
    assert!(device.said(&["hasn't been read"]));

    device.read(ready(Vec::new()));
    run(open(&mut device)).await;
    assert_eq!(
        *opened.lock().unwrap(),
        vec![Url::parse("https://github.com/o/r").unwrap()]
    );
}

/// Create pull request in a device window asks the device's gh to create
/// it in the dialog's checkout. When the device's answer is lost, the dialog
/// comes back saying the outcome is unknown, and nothing is sent again until
/// the user confirms they've checked GitHub.
#[test]
fn a_device_window_creates_its_pull_request_on_the_device() {
    use crate::github::CreatePullRequestRequest;

    let mut device = Device::new();
    device.read(ready(Vec::new()));
    let linked = device.linked.clone();
    drop(
        device
            .app
            .route_device_sidebar_action(device_ui::SidebarRoute::PullRequest {
                project_id: device.project_id,
                worktree_id: Some(device.worktree_id(&linked)),
            }),
    );
    drop(
        device
            .app
            .update(Message::PullRequestTitleChanged("Add reporting".into())),
    );
    drop(
        device
            .app
            .update(Message::PullRequestBaseChanged("main".into())),
    );
    let submitted = device.app.dialogs.pull_request.clone().expect("dialog");
    let generation = device.app.dialogs.pull_request_generation;

    drop(device.app.submit_pull_request(true));
    assert!(device.app.dialogs.pull_request.is_none());
    match device.app.device_github.created.take() {
        Some(RepositoryRequest::CreatePullRequest {
            worktree,
            request:
                CreatePullRequestRequest {
                    repository,
                    base,
                    head,
                    title,
                    ..
                },
        }) => {
            assert_eq!(worktree, linked);
            assert_eq!(repository, key());
            assert_eq!(
                (base.as_str(), head.as_str(), title.as_str()),
                ("main", "feat/reporting", "Add reporting")
            );
        }
        other => panic!("{other:?}"),
    }

    drop(device.app.update(Message::PullRequestCreated {
        dialog: Box::new(submitted),
        submission: uuid::Uuid::new_v4(),
        generation,
        result: device_creation(Err("the connection closed".into()), Some("lab")),
    }));
    let restored = device.app.dialogs.pull_request.as_ref().expect("restored");
    assert_eq!(restored.retry_confirmation, Some(false));
    // What may have happened leads; the device's own account stays beneath.
    let unknown = device
        .app
        .status
        .as_ref()
        .or_else(|| {
            device
                .app
                .notices
                .recent()
                .map(|entry| &entry.notice)
                .next()
        })
        .expect("reported");
    assert!(
        unknown
            .message
            .starts_with("GitHub may or may not have created")
    );
    assert!(
        unknown
            .details
            .as_deref()
            .is_some_and(|details| details.contains("lab didn't answer"))
    );

    drop(device.app.submit_pull_request(true));
    assert!(device.app.device_github.created.is_none(), "not confirmed");
    assert!(device.app.dialogs.pull_request.is_some());

    drop(device.app.update(Message::PullRequestRetryConfirmed(true)));
    drop(device.app.submit_pull_request(true));
    assert!(device.app.device_github.created.is_some(), "confirmed");
}

/// A device window's Create pull request whose project left the window
/// keeps the dialog and says why, rather than asking the device about no
/// checkout.
#[test]
fn a_device_pull_request_of_a_closed_project_keeps_the_dialog() {
    let mut device = Device::new();
    device.read(ready(Vec::new()));
    drop(
        device
            .app
            .route_device_sidebar_action(device_ui::SidebarRoute::PullRequest {
                project_id: device.project_id,
                worktree_id: Some(device.worktree_id(&device.main.clone())),
            }),
    );
    let dialog = device.app.dialogs.pull_request.as_mut().expect("dialog");
    dialog.worktree = None;
    dialog.title = "Add reporting".into();
    dialog.base = "trunk".into();
    device.app.sidebar_model.projects.clear();

    drop(device.app.submit_pull_request(true));
    assert!(device.app.dialogs.pull_request.is_some());
    assert!(device.app.device_github.created.is_none());
    assert!(device.said(&[PROJECT_CLOSED]));
}

#[test]
fn device_github_read_binds_restored_pull_request_pane_and_opens_pending_number() {
    let mut device = Device::new();
    let repository = device.project().repository.clone();
    let card = CardId::new();
    let view = crate::model::PullRequestView {
        repository: repository.clone(),
        selected_number: Some(7),
        file_panel_width: None,
        file_panel_collapsed: Some(false),
    };
    let pane = device.app.pull_request_pane(&view);
    assert!(pane.review.source().is_none());
    assert_eq!(pane.pending_number, Some(7));
    device
        .app
        .cards
        .insert(card, CardRuntime::PullRequests(Box::new(pane)));

    device.read(ready(vec![pull_request(7, "feat/reporting")]));

    let Some(CardRuntime::PullRequests(pane)) = device.app.cards.get(&card) else {
        panic!("expected pull request pane");
    };
    assert_eq!(
        pane.review.source().map(|source| &source.repository),
        Some(&key())
    );
    assert_eq!(pane.pending_number, None);
    assert_eq!(
        pane.review
            .target()
            .map(|target| target.pull_request.number),
        Some(7)
    );
}

#[test]
fn device_github_and_device_review_share_the_device_rate_limit_budget() {
    let host = "device-shared-budget-test.invalid";
    let custom_key = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    let scope = Cagents::device_polling_scope();

    let mut device = Device::new();
    device.read(Ok(GitHubRead {
        availability: GitHubAvailability::Ready {
            repository_key: custom_key.clone(),
            pull_requests: Vec::new(),
            read: None,
        },
        head_repositories: Vec::new(),
        remotes: None,
    }));
    assert_eq!(
        device.app.device_github_host(device.project_id).as_deref(),
        Some(host)
    );

    // A rate limit from device_github pauses the shared device scope without
    // touching the local host budget.
    drop(device.app.read_device_github(device.project_id, false));
    let reset = crate::github::polling::now() + 600;
    device.read(Ok(GitHubRead {
        availability: GitHubAvailability::RateLimited {
            limit: crate::github::polling::RateLimit::primary("graphql", reset),
        },
        head_repositories: Vec::new(),
        remotes: None,
    }));
    assert_eq!(
        crate::github::polling::with_scope(&scope, || {
            crate::github::polling::rate_limit(host).map(|limit| limit.retry_at)
        }),
        Some(reset)
    );
    assert!(crate::github::polling::rate_limit(host).is_none());

    // Conversely, a rate limit paused in the device scope (e.g. by DeviceReview)
    // prevents read_device_github from issuing another request even when the
    // project's last availability was Ready.
    let host2 = "device-review-pauses-sidebar-test.invalid";
    let custom_key2 = GitHubRepoKey::new(host2, None, "o", "r").unwrap();
    let mut device2 = Device::new();
    device2.read(Ok(GitHubRead {
        availability: GitHubAvailability::Ready {
            repository_key: custom_key2,
            pull_requests: Vec::new(),
            read: None,
        },
        head_repositories: Vec::new(),
        remotes: None,
    }));
    crate::github::polling::with_scope(&scope, || {
        crate::github::polling::pause(
            host2,
            crate::github::polling::RateLimit::primary("graphql", reset),
        );
    });
    drop(device2.app.read_device_github(device2.project_id, false));
    assert!(
        !device2.reading(),
        "shared device rate limit pauses sidebar GitHub reads too"
    );
}

#[test]
fn device_github_rate_limit_preserves_pending_number_and_outdated_sets_unavailable_reason() {
    let host = "device-pending-and-outdated-test.invalid";
    let custom_key = GitHubRepoKey::new(host, None, "o", "r").unwrap();

    // 1. Warm review_repositories + RateLimited preserves pending_number until Ready.
    let mut device = Device::new();
    device.read(Ok(GitHubRead {
        availability: GitHubAvailability::Ready {
            repository_key: custom_key.clone(),
            pull_requests: Vec::new(),
            read: None,
        },
        head_repositories: Vec::new(),
        remotes: None,
    }));
    let repository = device.project().repository.clone();
    let card = CardId::new();
    let view = crate::model::PullRequestView {
        repository: repository.clone(),
        selected_number: Some(7),
        file_panel_width: None,
        file_panel_collapsed: Some(false),
    };
    let pane = device.app.pull_request_pane(&view);
    device
        .app
        .cards
        .insert(card, CardRuntime::PullRequests(Box::new(pane)));

    drop(device.app.read_device_github(device.project_id, false));
    let reset = crate::github::polling::now() + 600;
    device.read(Ok(GitHubRead {
        availability: GitHubAvailability::RateLimited {
            limit: crate::github::polling::RateLimit::primary("unknown", reset),
        },
        head_repositories: Vec::new(),
        remotes: None,
    }));
    // Headerless "unknown" resource must bind to "graphql" in the device scope.
    let scope = Cagents::device_polling_scope();
    assert_eq!(
        crate::github::polling::with_scope(&scope, || {
            crate::github::polling::rate_limit(host).map(|limit| limit.retry_at)
        }),
        Some(reset),
        "unknown resource must bind to graphql in shared device scope"
    );
    let Some(CardRuntime::PullRequests(pane)) = device.app.cards.get(&card) else {
        panic!("expected pull request pane");
    };
    assert_eq!(
        pane.pending_number,
        Some(7),
        "RateLimited must keep pending_number instead of firing an uncached OpenNumber"
    );
    assert!(pane.review.target().is_none());

    // 2. Outdated device sets outdated guidance on open PR panes instead of clearing it.
    let mut outdated_device = Device::new();
    let outdated_repo = outdated_device.project().repository.clone();
    let outdated_card = CardId::new();
    let outdated_pane = outdated_device
        .app
        .pull_request_pane(&crate::model::PullRequestView {
            repository: outdated_repo,
            selected_number: None,
            file_panel_width: None,
            file_panel_collapsed: Some(false),
        });
    outdated_device.app.cards.insert(
        outdated_card,
        CardRuntime::PullRequests(Box::new(outdated_pane)),
    );
    outdated_device.read(Err(ReaderError::Other(format!(
        "{}: unknown variant `GitHub`",
        cagents_source_control::UNREADABLE_REQUEST
    ))));
    assert!(
        outdated_device
            .app
            .device_outdated_reason(outdated_device.project_id)
            .is_some_and(|reason| reason.contains("older cagents"))
    );
    let Some(CardRuntime::PullRequests(outdated_pane)) =
        outdated_device.app.cards.get(&outdated_card)
    else {
        panic!("expected pull request pane");
    };
    assert!(outdated_pane.review.source().is_none());
}

#[test]
fn device_reconnect_and_computer_wake_catch_up_pull_request_panes_respecting_rate_limit() {
    let host = "device-reconnect-catchup-test.invalid";
    let custom_key = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    let scope = Cagents::device_polling_scope();
    let device_name = crate::device::selected().map(|d| d.name.clone());

    let mut device = Device::new();
    device.app.refresh_ui.focused = true;
    device.app.refresh_ui.occluded = Some(false);
    let repository = device.project().repository.clone();
    let (visible_card, _) = device.app.add_pull_requests_card(repository.clone());
    let (hidden_card, _) = device.app.add_pull_requests_card(repository.clone());

    // Bind both panes to a DeviceReview using this window's device scope so
    // api.polling_ready reads the real `device:<name>` budget.
    for card in [visible_card, hidden_card] {
        let review_api = Arc::new(cagents_source_control::DeviceReview::with_transport(
            repository.clone(),
            device_name.clone(),
            Arc::new(|_| Err("test transport".into())),
        ));
        if let Some(CardRuntime::PullRequests(pane)) = device.app.cards.get_mut(&card) {
            pane.review = pull_request_review::State::with_git(review_api.clone(), review_api);
        }
    }
    // Keep only visible_card on screen; hide hidden_card.
    device.app.workspace.resize_viewport(600.0);
    drop(device.app.workspace.focus(visible_card));
    drop(device.app.workspace.hide_card(hidden_card));
    assert_eq!(
        device.app.workspace.visibility(visible_card),
        Some(VisibilityClass::Visible)
    );
    assert_ne!(
        device.app.workspace.visibility(hidden_card),
        Some(VisibilityClass::Visible)
    );

    // Load Ready so both panes bind source, then settle their initial list loads.
    device.read(Ok(GitHubRead {
        availability: GitHubAvailability::Ready {
            repository_key: custom_key.clone(),
            pull_requests: Vec::new(),
            read: None,
        },
        head_repositories: Vec::new(),
        remotes: None,
    }));
    for card in [visible_card, hidden_card] {
        let reply = if let Some(CardRuntime::PullRequests(pane)) = device.app.cards.get_mut(&card) {
            pull_request_review::test_support::browser_reply(
                &mut pane.review,
                0,
                Ok(crate::github::PullRequestPage {
                    pull_requests: Vec::new(),
                    next_cursor: None,
                }),
            )
        } else {
            panic!("expected pull request pane");
        };
        let _ = device.app.apply_pull_request_review(card, reply);
        let Some(CardRuntime::PullRequests(pane)) = device.app.cards.get(&card) else {
            panic!("expected pull request pane");
        };
        assert!(!pane.review.browser_is_refreshing());
    }

    // Simulate transient transport backoff while the project was disconnected.
    crate::github::polling::with_scope(&scope, || {
        crate::github::polling::failed_scoped(host);
    });
    assert!(!crate::github::polling::with_scope(&scope, || {
        crate::github::polling::ready(host, false)
    }));
    device.app.device_ui.disconnected.insert(device.project_id);

    // Reconnecting lifts transient transport backoff and immediately starts
    // refreshing the visible PR pane (even with < 30s monotonic elapsed), while
    // leaving the hidden pane non-refreshing.
    device.load(2);
    assert!(crate::github::polling::with_scope(&scope, || {
        crate::github::polling::ready(host, false)
    }));
    let Some(CardRuntime::PullRequests(vis)) = device.app.cards.get(&visible_card) else {
        panic!("expected visible pane");
    };
    assert!(
        vis.review.browser_is_refreshing(),
        "visible PR pane refreshes immediately on device reconnect"
    );
    let Some(CardRuntime::PullRequests(hid)) = device.app.cards.get(&hidden_card) else {
        panic!("expected hidden pane");
    };
    assert!(
        !hid.review.browser_is_refreshing(),
        "hidden PR pane does not issue a background request on reconnect"
    );

    // Finish the reconnect refresh, then verify computer_woke() catches up the
    // visible pane while keeping the hidden pane idle until shown.
    let reply =
        if let Some(CardRuntime::PullRequests(pane)) = device.app.cards.get_mut(&visible_card) {
            pull_request_review::test_support::browser_reply(
                &mut pane.review,
                0,
                Ok(crate::github::PullRequestPage {
                    pull_requests: Vec::new(),
                    next_cursor: None,
                }),
            )
        } else {
            panic!("expected visible pane");
        };
    let _ = device.app.apply_pull_request_review(visible_card, reply);
    drop(device.app.computer_woke(Duration::from_secs(300)));
    let Some(CardRuntime::PullRequests(vis)) = device.app.cards.get(&visible_card) else {
        panic!("expected visible pane");
    };
    assert!(
        vis.review.browser_is_refreshing(),
        "visible PR pane refreshes immediately on computer wake"
    );
    let Some(CardRuntime::PullRequests(hid)) = device.app.cards.get(&hidden_card) else {
        panic!("expected hidden pane");
    };
    assert!(
        !hid.review.browser_is_refreshing(),
        "hidden PR pane stays idle on computer wake until shown"
    );

    // Finish the wake refresh, then pause the device scope with a rate limit:
    // neither reconnect nor computer_woke() may start a request or clear the
    // active rate limit.
    let reply =
        if let Some(CardRuntime::PullRequests(pane)) = device.app.cards.get_mut(&visible_card) {
            pull_request_review::test_support::browser_reply(
                &mut pane.review,
                0,
                Ok(crate::github::PullRequestPage {
                    pull_requests: Vec::new(),
                    next_cursor: None,
                }),
            )
        } else {
            panic!("expected visible pane");
        };
    let _ = device.app.apply_pull_request_review(visible_card, reply);
    let reset = crate::github::polling::now() + 600;
    crate::github::polling::with_scope(&scope, || {
        crate::github::polling::pause(
            host,
            crate::github::polling::RateLimit::primary("graphql", reset),
        );
    });
    device.app.device_ui.disconnected.insert(device.project_id);
    device.load(3);
    drop(device.app.computer_woke(Duration::from_secs(300)));
    assert!(
        crate::github::polling::with_scope(&scope, || {
            crate::github::polling::rate_limit(host).is_some()
        }),
        "reconnect and wake must never clear an active GitHub rate limit"
    );
    let Some(CardRuntime::PullRequests(vis)) = device.app.cards.get(&visible_card) else {
        panic!("expected visible pane");
    };
    assert!(
        !vis.review.browser_is_refreshing(),
        "visible PR pane must not refresh during an active rate limit"
    );
}

fn pull_request_on_host(host: &str, number: u64, branch: &str) -> crate::github::PullRequest {
    let mut pr = pull_request(number, branch);
    pr.url = Url::parse(&format!("https://{host}/o/r/pull/{number}")).unwrap();
    pr
}

fn ready_on_host(
    host: &str,
    pull_requests: Vec<crate::github::PullRequest>,
) -> Result<GitHubRead, ReaderError> {
    let repo_key = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    let linked = PathBuf::from("/srv/device-only/demo/.worktrees/reporting");
    Ok(GitHubRead {
        availability: GitHubAvailability::Ready {
            repository_key: repo_key.clone(),
            pull_requests: pull_requests
                .into_iter()
                .map(|pr| {
                    let checks = pr.check_summaries();
                    (pr, checks)
                })
                .collect(),
            read: None,
        },
        head_repositories: vec![
            ("/srv/device-only/demo".into(), repo_key.clone()),
            (linked, repo_key),
        ],
        remotes: None,
    })
}

#[test]
fn device_transport_loss_does_not_blame_gh_auth_preserves_badges_and_self_heals_on_reconnect() {
    use crate::{
        control::ControlError,
        terminal_ipc::{FrameError, ProtocolErrorCode},
    };

    let expected_loss =
        "Lost the connection while reading GitHub. Check your connection and try again.";
    let host = "device-transport-loss-self-heal-test.invalid";

    // 1. Initial read interrupted by a typed IPC/SSH disconnect reports a
    // connection loss without blaming `gh auth status` or leaking raw IPC
    // framing jargon, and self-heals when the remote daemon returns.
    let mut device = Device::new();
    assert!(device.reading());
    drop(device.app.update(Message::DeviceGitHubRead {
        project_id: device.project_id,
        result: Err(ReaderError::from_control(ControlError::Frame(
            FrameError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "Connection reset by peer",
            )),
        ))),
    }));
    assert!(!device.reading());
    assert_eq!(device.project().github_status, expected_loss);
    assert_eq!(
        device.project().github_offer(),
        GitHubOffer::Refused(expected_loss)
    );
    assert!(!device.project().github_status.contains("gh auth status"));
    assert!(!device.project().github_status.contains("IPC frame"));

    drop(device.app.open_device_github(device.project_id));
    let shown = device
        .app
        .status
        .as_ref()
        .map(|notice| notice.message.clone())
        .unwrap_or_default();
    assert_eq!(shown, expected_loss);
    assert!(!shown.contains("gh auth status"), "{shown}");
    assert!(!shown.contains("IPC frame"), "{shown}");

    drop(device.app.device_daemon_returned_pull_requests());
    assert!(
        device.reading(),
        "daemon reconnect must re-trigger read_device_github for failed projects"
    );
    assert!(device.revalidated());

    drop(device.app.update(Message::DeviceGitHubRead {
        project_id: device.project_id,
        result: ready_on_host(host, vec![pull_request_on_host(host, 7, "feat/reporting")]),
    }));
    assert!(!device.reading());
    assert!(device.project().github_ready);
    assert!(device.project().lists_pull_requests());
    assert_eq!(device.badge(&device.linked.clone()), Some(7));

    // A healthy project with no interrupted read does not re-read on reconnect.
    drop(device.app.device_daemon_returned_pull_requests());
    assert!(!device.reading());

    // 2. A brief disconnect during a refresh of an already-Ready project keeps
    // existing PR badges and ready state instead of wiping them or blaming
    // `gh auth status` — even when the daemon error wording is completely
    // reworded — and still re-reads once the remote daemon returns.
    drop(device.app.read_device_github(device.project_id, true));
    assert!(device.reading());
    drop(device.app.update(Message::DeviceGitHubRead {
        project_id: device.project_id,
        result: Err(ReaderError::from_control(ControlError::Remote {
            code: ProtocolErrorCode::DaemonShutdownCommitted,
            message: "completely reworded daemon restart wording".into(),
            retryable: true,
        })),
    }));
    assert!(!device.reading());
    assert!(device.project().github_ready);
    assert!(device.project().lists_pull_requests());
    assert_eq!(device.project().display_pull_requests().len(), 1);
    assert_eq!(device.badge(&device.linked.clone()), Some(7));
    assert!(!device.project().github_status.contains("gh auth status"));
    assert!(!device.project().github_status.contains("IPC frame"));

    drop(device.app.device_daemon_returned_pull_requests());
    assert!(
        device.reading(),
        "daemon reconnect must re-read projects whose refresh lost the device connection"
    );
    assert!(device.revalidated());

    drop(device.app.update(Message::DeviceGitHubRead {
        project_id: device.project_id,
        result: ready_on_host(host, vec![pull_request_on_host(host, 8, "feat/reporting")]),
    }));
    assert!(!device.reading());
    assert_eq!(device.badge(&device.linked.clone()), Some(8));
    drop(device.app.device_daemon_returned_pull_requests());
    assert!(!device.reading());

    // 3. A non-connection GitHub CLI or remote error (even if its text happens
    // to contain phrasing like "lost the connection to ") surfaces as an error
    // and is not retried when the remote daemon reconnects.
    for message in [
        "gh: Bad credentials (HTTP 401)",
        "lost the connection to upstream",
    ] {
        let mut failed = Device::new();
        drop(failed.app.update(Message::DeviceGitHubRead {
            project_id: failed.project_id,
            result: Err(ReaderError::from_control(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: message.into(),
                retryable: false,
            })),
        }));
        assert!(!failed.reading(), "{message}");
        assert!(
            failed.project().github_status.contains("gh auth status"),
            "{message}"
        );
        drop(failed.app.device_daemon_returned_pull_requests());
        assert!(
            !failed.reading(),
            "non-connection error must not be retried on daemon reconnect: {message}"
        );
    }

    // 4. Reconnect re-read still respects an active GitHub rate limit on the
    // device scope.
    let rate_host = "device-disconnect-rate-limit-test.invalid";
    let scope = Cagents::device_polling_scope();
    let mut limited = Device::new();
    limited.read(ready_on_host(rate_host, Vec::new()));
    drop(limited.app.read_device_github(limited.project_id, true));
    drop(limited.app.update(Message::DeviceGitHubRead {
        project_id: limited.project_id,
        result: Err(ReaderError::from_control(ControlError::ReplyTimeout {
            timeout: Duration::from_secs(30),
            error: FrameError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out",
            )),
        })),
    }));
    let reset = crate::github::polling::now() + 600;
    crate::github::polling::with_scope(&scope, || {
        crate::github::polling::pause(
            rate_host,
            crate::github::polling::RateLimit::primary("graphql", reset),
        );
    });
    drop(limited.app.device_daemon_returned_pull_requests());
    assert!(
        !limited.reading(),
        "reconnect re-read must not bypass an active GitHub rate limit"
    );
}

#[test]
fn device_reconnect_while_read_is_in_flight_defers_one_conditional_reread() {
    use crate::{
        control::ControlError,
        terminal_ipc::{FrameError, ProtocolErrorCode},
    };

    // 1. Already-Ready project with a pre-reconnect refresh still hanging on a
    // dead stream when the remote daemon returns: once the stale transport
    // error lands, it keeps existing badges and immediately triggers one
    // conditional reconnect re-read (without looping on a second failure).
    let host = "device-inflight-reconnect-test.invalid";
    let mut device = Device::new();
    device.read(ready_on_host(
        host,
        vec![pull_request_on_host(host, 7, "feat/reporting")],
    ));
    drop(device.app.read_device_github(device.project_id, true));
    assert!(device.reading());

    drop(device.app.device_daemon_returned_pull_requests());
    drop(device.app.update(Message::DeviceGitHubRead {
        project_id: device.project_id,
        result: Err(ReaderError::from_control(ControlError::ReplyTimeout {
            timeout: Duration::from_secs(30),
            error: FrameError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out",
            )),
        })),
    }));
    assert!(device.project().github_ready);
    assert_eq!(device.badge(&device.linked.clone()), Some(7));
    assert!(
        device.reading(),
        "deferred reconnect re-read must start once the hanging read settles"
    );
    assert!(device.revalidated());

    // Bounded to one deferred retry: a second failure without another reconnect
    // does not spin.
    drop(device.app.update(Message::DeviceGitHubRead {
        project_id: device.project_id,
        result: Err(ReaderError::from_control(ControlError::Connect(
            std::io::Error::other("device connection is closed"),
        ))),
    }));
    assert!(!device.reading());

    // A subsequent reconnect recovers cleanly.
    drop(device.app.device_daemon_returned_pull_requests());
    assert!(device.reading());
    assert!(device.revalidated());
    drop(device.app.update(Message::DeviceGitHubRead {
        project_id: device.project_id,
        result: ready_on_host(host, vec![pull_request_on_host(host, 8, "feat/reporting")]),
    }));
    assert!(!device.reading());
    assert_eq!(device.badge(&device.linked.clone()), Some(8));

    // 2. Initial read still in flight when daemon returns triggers one
    // conditional re-read once its transport failure lands, while an explicit
    // uncached refresh (`again`) still takes precedence over conditional catch-up.
    let initial_host = "device-inflight-initial-reconnect-test.invalid";
    let mut initial = Device::new();
    assert!(initial.reading());
    drop(initial.app.device_daemon_returned_pull_requests());
    drop(initial.app.update(Message::DeviceGitHubRead {
        project_id: initial.project_id,
        result: Err(ReaderError::from_control(ControlError::Remote {
            code: ProtocolErrorCode::StartupRecoveryHeld,
            message: "completely reworded startup recovery wording".into(),
            retryable: false,
        })),
    }));
    assert!(!initial.project().github_status.contains("gh auth status"));
    assert!(initial.reading());
    assert!(initial.revalidated());

    drop(initial.app.read_device_github(initial.project_id, false));
    drop(initial.app.device_daemon_returned_pull_requests());
    drop(initial.app.update(Message::DeviceGitHubRead {
        project_id: initial.project_id,
        result: ready_on_host(
            initial_host,
            vec![pull_request_on_host(initial_host, 9, "feat/reporting")],
        ),
    }));
    assert!(initial.reading());
    assert!(
        !initial.revalidated(),
        "explicit uncached refresh must take precedence over conditional reconnect re-read"
    );
    drop(initial.app.update(Message::DeviceGitHubRead {
        project_id: initial.project_id,
        result: ready_on_host(
            initial_host,
            vec![pull_request_on_host(initial_host, 9, "feat/reporting")],
        ),
    }));
    assert!(!initial.reading());
    assert_eq!(initial.badge(&initial.linked.clone()), Some(9));

    // 3. Deferred in-flight reconnect re-read still respects an active rate limit.
    let rate_host = "device-inflight-rate-limit-test.invalid";
    let scope = Cagents::device_polling_scope();
    let mut limited = Device::new();
    limited.read(ready_on_host(rate_host, Vec::new()));
    drop(limited.app.read_device_github(limited.project_id, true));
    drop(limited.app.device_daemon_returned_pull_requests());
    let reset = crate::github::polling::now() + 600;
    crate::github::polling::with_scope(&scope, || {
        crate::github::polling::pause(
            rate_host,
            crate::github::polling::RateLimit::primary("graphql", reset),
        );
    });
    drop(limited.app.update(Message::DeviceGitHubRead {
        project_id: limited.project_id,
        result: Err(ReaderError::from_control(ControlError::ConnectionClosed)),
    }));
    assert!(
        !limited.reading(),
        "deferred reconnect re-read must respect an active GitHub rate limit"
    );
}

#[test]
fn device_github_updates_and_preserves_default_remote() {
    let mut device = Device::new();
    assert_eq!(device.project().default_remote, None);

    device.read(Ok(GitHubRead {
        availability: GitHubAvailability::NotAssociated,
        head_repositories: Vec::new(),
        remotes: Some(vec!["upstream".into(), "origin".into()]),
    }));
    assert_eq!(device.project().default_remote.as_deref(), Some("origin"));

    // An older daemon omits `remotes`, which must not clear what was already known.
    drop(device.app.read_device_github(device.project_id, false));
    device.read(Ok(GitHubRead {
        availability: GitHubAvailability::NotAssociated,
        head_repositories: Vec::new(),
        remotes: None,
    }));
    assert_eq!(device.project().default_remote.as_deref(), Some("origin"));

    // An explicit empty remote list clears the configured remote.
    drop(device.app.read_device_github(device.project_id, false));
    device.read(Ok(GitHubRead {
        availability: GitHubAvailability::NotAssociated,
        head_repositories: Vec::new(),
        remotes: Some(Vec::new()),
    }));
    assert_eq!(device.project().default_remote, None);
}
