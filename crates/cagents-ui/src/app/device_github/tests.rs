use super::*;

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

    fn read(&mut self, result: Result<GitHubRead, String>) {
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

fn ready(pull_requests: Vec<crate::github::PullRequest>) -> Result<GitHubRead, String> {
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
    device.read(Err(format!(
        "{}: unknown variant `GitHub`",
        cagents_source_control::UNREADABLE_REQUEST
    )));
    let status = device.project().github_status.clone();
    assert!(
        status.contains("older cagents") && status.contains("Update"),
        "{status}"
    );
    assert!(!device.project().github_ready);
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
}

/// Any other failure is GitHub's, shown as a local window shows it.
#[test]
fn a_device_read_failure_is_shown_as_github_unavailable() {
    let mut device = Device::new();
    device.read(Err("gh: connection refused".into()));
    assert!(!device.project().github_ready);
    assert_eq!(
        device.project().github_status,
        GitHubAvailability::Failed {
            detail: String::new()
        }
        .label()
    );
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
    device.read(Err("gh: connection refused".into()));
    device.load(2);
    assert!(device.revalidated(), "after a failure");
    device.read(Ok(GitHubRead {
        availability: GitHubAvailability::Unauthenticated,
        head_repositories: Vec::new(),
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
        Err(format!(
            "{}: unknown variant `GitHub`",
            cagents_source_control::UNREADABLE_REQUEST
        ))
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

/// A checkout that has a pull request opens it on GitHub rather than
/// offering to create another.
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
    let task = device
        .app
        .route_device_sidebar_action(device_ui::SidebarRoute::PullRequest {
            project_id: device.project_id,
            worktree_id: Some(device.worktree_id(&linked)),
        });
    run(task).await;
    assert_eq!(*opened.lock().unwrap(), vec![url]);
    assert!(device.app.dialogs.pull_request.is_none());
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
