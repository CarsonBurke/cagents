use super::*;

/// A listing of one project shows a worktree relative to its primary
/// checkout, so that path names the card from any directory; a branch
/// shared across projects still needs one.
#[test]
fn a_card_is_named_by_its_worktree_relative_to_the_primary_checkout() {
    let card = |project: &str, branch: &str, path: &str| {
        serde_json::from_value::<crate::work::Item>(serde_json::json!({
            "project": format!("/{project}/.git"),
            "project_name": project,
            "key": {"branch": branch},
            "branch": branch,
            "worktree": {
                "path": path,
                "primary": false,
                "locked": false,
                "created_at_unix_ms": null
            },
            "head": null,
            "comparison": null,
            "dirty": null,
            "pull_request": null,
            "linear": null,
            "sessions": [],
            "last_activity": null,
            "error": null,
            "column": "landed",
            "derived": "landed",
            "pinned": false
        }))
        .unwrap()
    };
    let project = |name: &str| crate::work::Project {
        repository: format!("/{name}/.git").into(),
        name: name.into(),
        root: Some(format!("/{name}").into()),
        base: None,
        scanned_at_unix_ms: None,
        scan_error: None,
        forge: Forge::NotGitHub,
    };
    let board = Board {
        generated_at_unix_ms: 0,
        stale_after_days: 7,
        projects: vec![project("app"), project("docs")],
        items: vec![
            card("app", "fix", "/app/.worktrees/fix"),
            card("docs", "fix", "/docs/.worktrees/fix"),
            card("docs", "other", "/elsewhere/other"),
        ],
        linear_unavailable: None,
    };
    let missing = crate::work::ItemKey::Worktree("/missing".into());
    let mut replaced = board.clone();
    replaced.items[0].key = crate::work::ItemKey::Worktree("/replacement".into());
    replaced.items[0].branch = Some(missing.storage_key());
    assert!(
        Handle::card(&replaced, &missing.storage_key()).is_ok(),
        "the CLI still resolves aliases"
    );
    assert!(
        Handle::exact_card(&replaced, Path::new("/app/.git"), &missing).is_err(),
        "a board intent cannot fall through to a branch alias"
    );
    assert_eq!(
        Handle::exact_card(
            &board,
            Path::new("/docs/.git"),
            &crate::work::ItemKey::Branch("fix".into())
        )
        .unwrap()
        .project,
        Path::new("/docs/.git")
    );
    let named = |name: &str| Handle::card(&board, name).map(|item| item.worktree.unwrap().path);
    assert_eq!(
        named(".worktrees/fix").unwrap_err(),
        "2 cards are named .worktrees/fix, in app, docs; choose one with --project"
    );
    let app = Board {
        projects: vec![project("app")],
        items: board.items[..1].to_vec(),
        ..board.clone()
    };
    assert_eq!(
        Handle::card(&app, "./.worktrees/fix")
            .unwrap()
            .branch
            .as_deref(),
        Some("fix")
    );
    assert_eq!(named("other").unwrap(), Path::new("/elsewhere/other"));
    assert!(named("worktrees/fix").is_err());
}

#[test]
fn work_project_reads_skip_unrelated_view_history() {
    use crate::workspace_model::ModelEdit;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("registry.sqlite3");
    let mut registry = super::super::model::Registry::at(&path).unwrap();
    let repo = directory.path().join("repo");
    let folder = directory.path().join("folder");
    for (repository, name, kind) in [
        (&repo, "Repo", ProjectKind::Git),
        (&folder, "Folder", ProjectKind::Folder),
    ] {
        registry
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: name.into(),
                kind,
            })
            .unwrap();
    }

    // A project read has no reason to decode an unrelated pane tombstone.
    let db = rusqlite::Connection::open(path).unwrap();
    let scope: i64 = db
        .query_row(
            "INSERT INTO view_scopes(repository, worktree, revision) VALUES (?1, ?1, 0)
                 RETURNING id",
            [folder.to_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    db.execute(
        "INSERT INTO retired_panes(scope, pane, ordinal, retired_at_unix_ms)
             VALUES (?1, 'unreadable', 1, 0)",
        [scope],
    )
    .unwrap();
    assert!(registry.model().is_err());

    let host = super::super::service::test_host();
    host.services()
        .set_execution_registry(Some(Arc::new(crate::host::model::RegistryMutex::new(
            "registry", registry,
        ))));
    let handle = Handle::idle(Arc::downgrade(&host));
    for scope in [
        Scope::All,
        Scope::Project(repo.clone()),
        Scope::Project("rEpO".into()),
    ] {
        assert_eq!(
            handle.resolve(&host, &scope).unwrap(),
            vec![ModelProject {
                repository: repo.clone(),
                name: "Repo".into(),
                kind: ProjectKind::Git,
                ordinal: 1
            }]
        );
    }
    assert_eq!(
        handle.resolve(&host, &Scope::Project(folder)).unwrap_err(),
        "Folder is not a Git project"
    );
    assert!(Scanner::default().refresh_projects(&handle, &host));
    assert_eq!(
        handle.shared().projects.keys().collect::<Vec<_>>(),
        vec![&repo]
    );
}

#[test]
fn work_scanner_reads_projects_on_committed_changes() {
    use crate::workspace_model::ModelEdit;

    let directory = tempfile::tempdir().unwrap();
    let registry = Arc::new(crate::host::model::RegistryMutex::new(
        "registry",
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    ));
    let host = super::super::service::test_host();
    let handle = Handle::idle(Arc::downgrade(&host));
    {
        let state = host.lock().unwrap();
        state.services.set_work(Some(handle.clone()));
        state
            .services
            .set_execution_registry(Some(registry.clone()));
    }
    let mut scanner = Scanner {
        settings_checked: Some(Instant::now()),
        ..Scanner::default()
    };
    let project = directory.path().join("repo");
    let edit = |edit| {
        let applied = registry.lock().unwrap().apply_delta(&edit).unwrap();
        assert!(applied.changed);
        host.lock().unwrap().announce_model_edit(
            0,
            applied.receipt.sequence,
            &edit,
            &applied.receipt.effects,
        );
    };
    scanner.tick(&handle, &host);
    assert!(handle.shared().projects.is_empty());
    edit(ModelEdit::OpenProject {
        repository: project.clone(),
        name: "Repo".into(),
        kind: ProjectKind::Git,
    });
    assert_ne!(scanner.project_generation, handle.project_generation());
    scanner.tick(&handle, &host);
    assert_eq!(handle.shared().projects[&project].name, "Repo");
    assert_eq!(scanner.project_generation, handle.project_generation());

    // With no project edge, a later scanner tick needs no registry read.
    host.services().set_execution_registry(None);
    scanner.tick(&handle, &host);
    assert!(scanner.project_retry.is_none());
    host.services()
        .set_execution_registry(Some(registry.clone()));

    let mut first_read = true;
    let (selected, shared) = handle
        .trackable_projects(true, || {
            let selected = handle.resolve(&host, &Scope::All);
            if std::mem::take(&mut first_read) {
                // An older board request may have resolved its project just
                // before the close and resumed after the scanner applied it.
                edit(ModelEdit::CloseProject {
                    repository: project.clone(),
                });
                scanner.tick(&handle, &host);
            }
            selected
        })
        .unwrap();
    assert!(
        selected.is_empty(),
        "discard the pre-close project snapshot"
    );
    assert!(shared.projects.is_empty());
}

#[test]
fn work_settings_snapshot_follows_replacement_and_deletion() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings.toml");
    let replacement = directory.path().join("settings.new");
    let mut preference = StalePreference::default();
    std::fs::write(&path, "work_stale_after_days = 14\n").unwrap();
    assert_eq!(preference.read(Some(&path)), 14);
    assert!(preference.cached.is_some());
    assert_eq!(preference.read(Some(&path)), 14);
    std::fs::write(&replacement, "work_stale_after_days = 21\n").unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    assert_eq!(preference.read(Some(&path)), 21);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        preference.read(Some(&path)),
        crate::work::DEFAULT_STALE_AFTER_DAYS
    );
    assert!(preference.cached.is_none());
}

pub(super) fn test_project(repository: &str) -> ModelProject {
    ModelProject {
        repository: repository.into(),
        name: "repo".into(),
        kind: ProjectKind::Git,
        ordinal: 0,
    }
}

fn polling_handle() -> Handle {
    Handle::idle(Weak::new())
}

fn git(root: &Path, arguments: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(["-c", "commit.gpgsign=false"])
        // Which a commit starts, and which prunes and locks here on its own.
        .args(["-c", "maintenance.auto=false"])
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Scans all of `repository`, which `handle` tracks, as a worker would.
fn scan_fully(handle: &Handle, repository: &Path) {
    let job = {
        let mut shared = handle.shared();
        let tracked = shared.projects.get_mut(repository).unwrap();
        tracked.scans_started += 1;
        Job {
            repository: repository.to_owned(),
            id: tracked.id,
            first: tracked.local.is_none(),
            previous: tracked.local.clone(),
            change: full_change(),
            full: true,
            in_use: Arc::default(),
            hints: tracked.hints.clone(),
            sequence: tracked.scans_started,
        }
    };
    let result = scan::scan(scan::Input {
        id: job.id,
        repository: &job.repository,
        previous: job.previous.as_deref(),
        change: &job.change,
        full: job.full,
        in_use: &job.in_use,
        hints: &job.hints,
        now_unix_ms: now_unix_ms(),
        cancellation: &handle.0.cancellation,
    });
    handle.publish(job, result);
}

/// A board waits for no measuring: a card says what its work does at once,
/// and how much that is on a later board, which watchers are sent.
#[test]
fn cards_are_measured_after_the_board_that_lacks_their_size() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let linked = directory.path().join("linked");
    std::fs::create_dir(&root).unwrap();
    git(&root, ["init", "-q", "-b", "main"]);
    git(&root, ["commit", "-q", "--allow-empty", "-m", "initial"]);
    let checkout = linked.to_str().unwrap();
    git(&root, ["worktree", "add", "-q", "-b", "cache", checkout]);
    std::fs::write(linked.join("cache.txt"), "kept\nkept\n").unwrap();
    git(&linked, ["add", "."]);
    git(&linked, ["commit", "-q", "-m", "Add a cache"]);

    let repository = root.join(".git");
    let handle = polling_handle();
    handle.shared().track(&repository, "repo", 0, None).forge = Forge::NotGitHub;
    scan_fully(&handle, &repository);
    let host = super::super::service::test_host();
    let selected = [test_project(repository.to_str().unwrap())];
    let card = || {
        let board = handle.assemble(&host, &selected);
        assert_eq!(board.items.len(), 1);
        board.items.into_iter().next().unwrap()
    };
    let unmeasured = card();
    assert_eq!(unmeasured.title(), "Add a cache");
    assert_eq!(unmeasured.size(), None);

    let observed = handle.0.publisher.observe().unwrap();
    let worker = std::thread::spawn({
        let handle = handle.clone();
        move || handle.size_loop()
    });
    handle.0.publisher.wait(observed, Duration::from_secs(30));
    assert_eq!(
        card().size(),
        Some(crate::work::Size {
            additions: 2,
            deletions: 0,
            files: 1,
        })
    );
    assert!(handle.0.unmeasured.pop().is_none(), "measured once");

    // The branch moves on: its old size goes once its new one is known.
    git(&linked, ["commit", "-q", "--allow-empty", "-m", "Again"]);
    scan_fully(&handle, &repository);
    let observed = handle.0.publisher.observe().unwrap();
    assert_eq!(card().size(), None);
    handle.0.publisher.wait(observed, Duration::from_secs(30));
    assert_eq!(card().size().map(|size| size.files), Some(1));
    assert_eq!(handle.shared().sizes.len(), 1);
    handle.0.unmeasured.stop();
    worker.join().unwrap();
}

#[cfg(target_os = "linux")] // Writes on-disk ref names that APFS rejects.
fn non_utf8_branch_work_cards(previous_scan: bool) {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let linked = directory.path().join("linked");
    std::fs::create_dir(&root).unwrap();
    git(&root, ["init", "-q", "-b", "main"]);
    git(&root, ["commit", "-q", "--allow-empty", "-m", "initial"]);
    git(
        &root,
        [
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            linked.to_str().unwrap(),
        ],
    );
    let repository = root.join(".git");
    let handle = polling_handle();
    handle.shared().track(&repository, "repo", 0, None).forge = Forge::NotGitHub;
    let refresh = || scan_fully(&handle, &repository);
    if previous_scan {
        refresh();
        assert!(handle.shared().projects[&repository].local.is_some());
    }

    let legacy_name = OsStr::from_bytes(b"legacy-\xff");
    let legacy_ref = OsStr::from_bytes(b"refs/heads/legacy-\xff");
    let literal_name = "legacy-\u{fffd}";
    git(
        &root,
        [OsStr::new("update-ref"), legacy_ref, OsStr::new("HEAD")],
    );
    git(&root, ["branch", literal_name]);
    let legacy = directory.path().join("legacy");
    let literal = directory.path().join("literal");
    git(
        &root,
        [
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("-q"),
            legacy.as_os_str(),
            legacy_name,
        ],
    );
    git(
        &root,
        [
            "worktree",
            "add",
            "-q",
            literal.to_str().unwrap(),
            literal_name,
        ],
    );
    git(
        &legacy,
        ["commit", "-q", "--allow-empty", "-m", "legacy work"],
    );
    git(
        &legacy,
        ["commit", "-q", "--allow-empty", "-m", "more legacy work"],
    );
    git(
        &literal,
        ["commit", "-q", "--allow-empty", "-m", "literal work"],
    );
    git(
        &literal,
        ["commit", "-q", "--allow-empty", "-m", "more literal work"],
    );
    git(
        &literal,
        ["commit", "-q", "--allow-empty", "-m", "third literal work"],
    );
    let legacy_head = git(&legacy, ["rev-parse", "HEAD"]);
    let literal_head = git(&literal, ["rev-parse", "HEAD"]);
    assert_ne!(legacy_head, literal_head);
    std::fs::write(legacy.join("legacy.txt"), "legacy work\n").unwrap();
    std::fs::write(literal.join("literal.txt"), "literal work\n").unwrap();
    std::fs::write(literal.join("another.txt"), "more literal work\n").unwrap();
    let key = crate::github::GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
    let snapshot = forge::Snapshot {
        repository: key.clone(),
        remotes: vec![key],
        pull_requests: vec![
            serde_json::from_value(serde_json::json!({
                "number": 7, "title": "Literal branch PR", "state": "OPEN", "isDraft": false,
                "headRefName": literal_name, "headRefOid": literal_head,
                "headRepository": {"name": "repo"}, "headRepositoryOwner": {"login": "me"},
                "baseRefName": "main", "updatedAt": "2026-10-01T00:00:00Z",
                "url": "https://github.com/me/repo/pull/7"
            }))
            .unwrap(),
        ],
        others: BTreeMap::new(),
        read: None,
        others_read: BTreeMap::new(),
        validator: None,
    };
    handle.shared().projects.get_mut(&repository).unwrap().hints = Arc::new(snapshot.hints());
    git(
        &linked,
        ["commit", "-q", "--allow-empty", "-m", "feature work"],
    );
    let head = git(&linked, ["rev-parse", "HEAD"]);
    std::fs::write(root.join("primary.txt"), "primary work\n").unwrap();
    std::fs::write(linked.join("feature.txt"), "linked work\n").unwrap();
    refresh();

    let shared = handle.shared();
    let tracked = &shared.projects[&repository];
    let board = board::assemble(
        &[board::ProjectView {
            repository: &repository,
            name: &tracked.name,
            local: tracked.local.as_deref(),
            scan_error: tracked.scan_error.as_deref(),
            forge: &tracked.forge,
            snapshot: Some(&snapshot),
        }],
        &board::Context {
            now_unix_ms: now_unix_ms(),
            stale_after_days: shared.stale_after_days,
            pins: &shared.pins,
            session_activity: &shared.session_activity,
            sizes: &shared.sizes,
            sessions: &[],
            tickets: &shared.tickets,
            linear_unavailable: None,
        },
    );
    assert_eq!(board.projects[0].scan_error, None);
    assert_eq!(
        board.items.len(),
        4,
        "ordinary and both legacy worktrees have cards"
    );
    for branch in ["main", "feature"] {
        let item = board
            .items
            .iter()
            .find(|item| item.branch.as_deref() == Some(branch))
            .unwrap();
        assert_eq!(item.error, None);
        assert_eq!(item.dirty.as_ref().unwrap().paths, 1);
        if branch == "feature" {
            assert_eq!(item.head.as_ref().unwrap().oid, head);
            assert_eq!(item.comparison.as_ref().unwrap().ahead, 1);
        }
    }
    let card_at = |path: &Path| {
        board
            .items
            .iter()
            .find(|item| {
                item.worktree
                    .as_ref()
                    .is_some_and(|worktree| worktree.path == path)
            })
            .unwrap()
    };
    let raw_card = card_at(&legacy);
    let literal_card = card_at(&literal);
    assert_eq!(raw_card.branch.as_deref(), Some(r"legacy-\xFF"));
    assert_eq!(literal_card.branch.as_deref(), Some(literal_name));
    assert_eq!(raw_card.label(), r"legacy-\xFF");
    assert_eq!(literal_card.label(), literal_name);
    assert_ne!(raw_card.label(), literal_card.label());
    assert_ne!(raw_card.key, literal_card.key);
    assert_eq!(raw_card.head.as_ref().unwrap().oid, legacy_head);
    assert_eq!(literal_card.head.as_ref().unwrap().oid, literal_head);
    assert_eq!(raw_card.comparison.as_ref().unwrap().ahead, 2);
    assert_eq!(literal_card.comparison.as_ref().unwrap().ahead, 3);
    assert_eq!(raw_card.comparison.as_ref().unwrap().behind, 0);
    assert_eq!(literal_card.comparison.as_ref().unwrap().behind, 0);
    assert_eq!(raw_card.dirty.as_ref().unwrap().paths, 1);
    assert_eq!(literal_card.dirty.as_ref().unwrap().paths, 2);
    assert!(raw_card.pull_request.is_none());
    assert_eq!(literal_card.pull_request.as_ref().unwrap().number, 7);
    // Commands resolve the exact identity, and the label the table
    // shows names the same card without aliasing the literal branch.
    for name in [raw_card.key.storage_key(), raw_card.label()] {
        assert_eq!(Handle::card(&board, &name).unwrap().key, raw_card.key);
    }
    assert_eq!(
        Handle::card(&board, literal_name).unwrap().key,
        literal_card.key
    );
    assert_eq!(tracked.local.as_ref().unwrap().branch_names.len(), 4);
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_branch_preserves_first_work_cards() {
    non_utf8_branch_work_cards(false);
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_branch_preserves_refreshed_work_cards() {
    non_utf8_branch_work_cards(true);
}

#[test]
fn disconnecting_an_unrelated_client_does_not_wake_the_forge() {
    let handle = polling_handle();
    let generation = handle.0.forge.observe();
    handle.unwatch(1);
    assert_eq!(handle.0.forge.observe(), generation);
}

#[test]
fn last_work_watcher_detaching_restores_idle_polling_without_an_extra_read() {
    let handle = polling_handle();
    let first = Arc::new(DeliveryQueue::new(1, 16));
    let second = Arc::new(DeliveryQueue::new(2, 16));
    {
        let mut publication = handle.publication();
        publication.watchers.insert(1, Arc::downgrade(&first));
        publication.watchers.insert(2, Arc::downgrade(&second));
    }
    let last = Instant::now();
    {
        let mut shared = handle.shared();
        let tracked = shared.track(Path::new("/fixture/repo"), "repo", 0, None);
        tracked.last_poll = Some(last);
        tracked.next_poll = last + forge::interval(false, 0);
        shared.set_watching(true);
        assert_eq!(
            shared.projects[Path::new("/fixture/repo")].next_poll,
            last + forge::WATCHED_INTERVAL
        );
    }
    handle.unwatch(1);
    assert!(
        handle.shared().board_being_read(),
        "the other window still reads Work"
    );
    handle.unwatch(2);
    let shared = handle.shared();
    assert!(
        !shared.board_being_read(),
        "UI watches leave no two-minute read lease"
    );
    assert_eq!(
        shared.projects[Path::new("/fixture/repo")].next_poll,
        last + forge::interval(false, 0)
    );
}

#[test]
fn work_watcher_changes_preserve_cli_reads_explicit_refresh_and_backoff() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let last = Instant::now();
    let tracked = shared.track(Path::new("/fixture/repo"), "repo", 0, None);
    tracked.last_poll = Some(last);
    tracked.failures = 2;
    tracked.poll_requested = true;
    tracked.read_at = Some(last);
    shared.set_watching(true);
    shared.set_watching(false);
    let tracked = &shared.projects[Path::new("/fixture/repo")];
    assert!(
        tracked.being_read(shared.watching),
        "an explicit CLI read retains its own lease"
    );
    assert_eq!(tracked.next_poll, last + forge::interval(true, 2));
    assert!(
        tracked.poll_requested,
        "an explicit fresh request is not lost"
    );
    shared
        .projects
        .get_mut(Path::new("/fixture/repo"))
        .unwrap()
        .read_at = Some(last - READ_WINDOW);
    shared.set_watching(true);
    shared.set_watching(false);
    assert!(!shared.projects[Path::new("/fixture/repo")].being_read(shared.watching));
    assert_eq!(
        shared.projects[Path::new("/fixture/repo")].next_poll,
        last + forge::interval(false, 2)
    );
}

/// A watched conversation reads its own project. The others keep the
/// unwatched cadence, and the board's tickets stay unread.
#[test]
fn reading_one_project_leaves_the_others_at_the_unwatched_cadence() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let last = Instant::now() - forge::WATCHED_INTERVAL;
    for name in ["read", "other"] {
        let tracked = shared.track(&Path::new("/fixture").join(name), name, 0, None);
        tracked.last_poll = Some(last);
        tracked.next_poll = last + forge::interval(false, 0);
    }
    let watching = shared.watching;
    let read = shared.track(Path::new("/fixture/read"), "read", 0, None);
    assert!(read.read(watching), "the first read reschedules the poller");
    assert_eq!(read.next_poll, last + forge::WATCHED_INTERVAL);
    assert!(
        read.poll_requested,
        "a listing gone stale while unread is refreshed"
    );
    assert!(!read.read(watching), "a repeated read changes nothing");
    assert!(!shared.board_being_read());
    let other = &shared.projects[Path::new("/fixture/other")];
    assert!(!other.being_read(shared.watching));
    assert_eq!(other.next_poll, last + forge::interval(false, 0));
    assert!(!other.poll_requested);

    // A window watching the board and leaving keeps each project's own
    // cadence.
    shared.set_watching(true);
    shared.set_watching(false);
    assert_eq!(
        shared.projects[Path::new("/fixture/read")].next_poll,
        last + forge::WATCHED_INTERVAL
    );
    assert_eq!(
        shared.projects[Path::new("/fixture/other")].next_poll,
        last + forge::interval(false, 0)
    );
}

/// A scoped board request reads its projects and the tickets; the next
/// poll of each is due at its own cadence.
#[test]
fn a_board_request_reads_only_the_projects_in_its_scope() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    for name in ["read", "other", "local"] {
        let tracked = shared.track(&Path::new("/fixture").join(name), name, 0, None);
        tracked.forge = Forge::Pending;
    }
    shared
        .projects
        .get_mut(Path::new("/fixture/local"))
        .unwrap()
        .forge = Forge::NotGitHub;
    shared.read_board(&[
        test_project("/fixture/read"),
        test_project("/fixture/local"),
    ]);
    assert!(shared.board_being_read());
    let watching = shared.watching;
    let interval =
        |name: &str| shared.projects[&Path::new("/fixture").join(name)].forge_interval(watching);
    assert_eq!(interval("read"), forge::WATCHED_INTERVAL);
    assert_eq!(interval("other"), forge::interval(false, 0));
    assert_eq!(interval("local"), forge::NOT_GITHUB_INTERVAL);
    // A window watching the board reads every project.
    assert_eq!(
        shared.projects[Path::new("/fixture/other")].forge_interval(true),
        forge::WATCHED_INTERVAL
    );
}

/// A read while failing keeps the backoff, only shortened to the watched
/// one, and asks for no extra poll.
#[test]
fn reading_a_failing_project_keeps_its_backoff() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let last = Instant::now() - forge::WATCHED_INTERVAL;
    let tracked = shared.track(Path::new("/fixture/repo"), "repo", 0, None);
    tracked.last_poll = Some(last);
    tracked.failures = 2;
    tracked.next_poll = last + forge::interval(false, 2);
    assert!(tracked.read(false));
    assert_eq!(tracked.next_poll, last + forge::interval(true, 2));
    assert!(!tracked.poll_requested);
}

/// A window that starts watching brings a failing poll forward to one
/// watched interval after its last attempt, however far its backoff had
/// grown, but never ahead of a rate limit's reset or a healthy deadline.
#[test]
fn a_window_coming_to_look_retries_a_failing_poll_and_leaves_a_rate_limit_to_its_reset() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let last = Instant::now() - forge::WATCHED_INTERVAL;
    let failing = shared.track(Path::new("/fixture/failing"), "failing", 0, None);
    failing.last_poll = Some(last);
    failing.failures = 6;
    failing.next_poll = last + forge::interval(true, 6);
    let limited = shared.track(Path::new("/fixture/limited"), "limited", 1, None);
    limited.last_poll = Some(last);
    // As `poll_failed` leaves a rate-limited project: no failures, paused.
    limited.failures = 0;
    limited.paused_until = Some(crate::github::polling::now() + 600);
    limited.next_poll = pause_ends(limited.paused_until.unwrap());
    let limited_deadline = limited.next_poll;
    let healthy = shared.track(Path::new("/fixture/healthy"), "healthy", 2, None);
    healthy.last_poll = Some(last);
    healthy.next_poll = last + forge::interval(true, 0);
    let healthy_deadline = healthy.next_poll;
    shared.retry_failed_polls();
    let project = |path: &str| &shared.projects[Path::new(path)];
    assert_eq!(
        project("/fixture/failing").next_poll,
        last + forge::WATCHED_INTERVAL
    );
    assert_eq!(
        project("/fixture/failing").failures,
        6,
        "the backoff resumes if it fails again"
    );
    assert!(!project("/fixture/failing").poll_requested);
    assert_eq!(project("/fixture/limited").next_poll, limited_deadline);
    assert_eq!(project("/fixture/healthy").next_poll, healthy_deadline);
}

fn rate_limited(reset_in: Duration) -> forge::Outcome {
    forge::Outcome::Failed(forge::Failure {
        message: "GitHub rate limit reached. Retrying at 18:42 UTC".into(),
        retry_at: Some(crate::github::polling::now() + reset_in.as_secs()),
        renamed: false,
        unanswered: false,
    })
}

#[test]
fn a_listing_that_reads_again_ends_the_lookups_outage() {
    let synced = |error: Option<&str>| Forge::Synced {
        at_unix_ms: 1_000,
        error: error.map(str::to_owned),
    };
    let unavailable = Forge::Unavailable {
        reason: "gh: failed".into(),
    };
    assert!(listing_recovered(
        &synced(Some("gh: failed")),
        &synced(None)
    ));
    assert!(listing_recovered(&unavailable, &synced(None)));
    assert!(!listing_recovered(&synced(None), &synced(None)));
    assert!(!listing_recovered(&Forge::Pending, &synced(None)));
    assert!(!listing_recovered(
        &unavailable,
        &synced(Some("gh: failed"))
    ));
}

/// A rate limit pauses a project until it resets, however it is read or
/// watched meanwhile, and then polls at its usual cadence, not after an
/// outage's doubling backoff, earlier outages included.
#[test]
fn a_rate_limited_project_polls_again_when_the_limit_resets() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let tracked = shared.track(Path::new("/fixture/repo"), "repo", 0, None);
    tracked.failures = 3;
    let polled = Instant::now();
    tracked.last_poll = Some(polled);
    let reset_in = Duration::from_secs(20 * 60);
    tracked.polled(rate_limited(reset_in), 1_000, true);
    assert_eq!(tracked.failures, 0, "a rate limit is not an outage");
    assert!(tracked.paused());
    let reset = tracked.next_poll;
    let early = Duration::from_secs(5);
    assert!(reset >= polled + reset_in && reset <= Instant::now() + reset_in + early);
    assert!(!tracked.forge_due(Instant::now()));

    // Reading it neither brings the poll forward nor asks for one, nor
    // does a window arriving or leaving, beyond the second the wall
    // clock may tick meanwhile.
    let near = |at: Instant| at.max(reset) - at.min(reset) <= Duration::from_secs(1);
    tracked.read_at = Some(polled - READ_WINDOW);
    tracked.last_poll = Some(polled - forge::WATCHED_INTERVAL);
    tracked.read(false);
    assert!(near(tracked.next_poll));
    assert!(!tracked.poll_requested);
    shared.set_watching(true);
    assert!(near(shared.projects[Path::new("/fixture/repo")].next_poll));
    shared.set_watching(false);
    assert!(near(shared.projects[Path::new("/fixture/repo")].next_poll));

    // A reset passed by the wall clock is due, though a suspend kept
    // the monotonic deadline from arriving.
    let tracked = shared.projects.get_mut(Path::new("/fixture/repo")).unwrap();
    tracked.paused_until = Some(crate::github::polling::now());
    assert!(tracked.forge_due(Instant::now()));

    // An outage still backs off, and clears the pause.
    tracked.polled(
        forge::Outcome::Failed(forge::Failure::from("network unreachable".to_owned())),
        1_000,
        true,
    );
    assert_eq!(tracked.failures, 1);
    assert!(tracked.paused_until.is_none());
    assert_eq!(
        tracked.forge,
        Forge::Unavailable {
            reason: "network unreachable".into()
        }
    );
    // So does a reset about now, which means the clocks disagree.
    tracked.polled(rate_limited(Duration::from_secs(1)), 1_000, true);
    assert_eq!(tracked.failures, 2);
    assert!(!tracked.paused());
}

/// A board read during a pause doesn't ask for a poll the limit would
/// refuse; once the limit resets, one does.
#[test]
fn a_board_read_during_a_rate_limit_waits_for_the_reset() {
    let handle = polling_handle();
    let selected = [test_project("/fixture/repo")];
    {
        let mut shared = handle.shared();
        let tracked = shared.track(&selected[0].repository, &selected[0].name, 0, None);
        tracked.local = Some(Arc::new(scan::Local::default()));
        tracked.pending = None;
        tracked.polled(rate_limited(Duration::from_secs(600)), 1_000, false);
        tracked.last_poll = Some(Instant::now() - forge::WATCHED_INTERVAL);
    }
    handle.settle(&selected, false, handle.shared());
    assert!(!handle.shared().projects[&selected[0].repository].poll_requested);

    handle
        .shared()
        .projects
        .get_mut(&selected[0].repository)
        .unwrap()
        .paused_until = Some(crate::github::polling::now());
    handle.settle(&selected, false, handle.shared());
    assert!(handle.shared().projects[&selected[0].repository].poll_requested);
}

#[test]
fn only_a_persons_refresh_has_tickets_that_could_not_be_read_tried_again() {
    const PERSON: ClientId = 1;
    const AGENT: ClientId = 2;
    let directory = tempfile::tempdir().unwrap();
    let registry =
        super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap();
    let host = super::super::service::test_host();
    let work = Handle::idle(Arc::downgrade(&host));
    host.services().set_work(Some(work.clone()));
    host.services()
        .set_execution_registry(Some(Arc::new(crate::host::model::RegistryMutex::new(
            "registry", registry,
        ))));
    for (client, in_agent_session) in [(PERSON, false), (AGENT, true)] {
        host.lock().unwrap().register_client(client);
        host.client_standing()
            .record_peer(client, None, None, in_agent_session, false, None);
    }
    let retries = |client, fresh| {
        crate::host::client::process_request(
            &host,
            client,
            crate::terminal_ipc::ClientRequest::Work(Request::Board {
                scope: Scope::All,
                fresh,
            }),
        )
        .unwrap();
        std::mem::take(&mut work.shared().refresh_tickets)
    };
    assert!(retries(PERSON, true));
    assert!(!retries(PERSON, false));
    assert!(!retries(AGENT, true));
}

#[test]
fn work_watcher_reconnect_preserves_failed_backoff_but_refreshes_healthy_stale_data() {
    let handle = polling_handle();
    let selected = [test_project("/fixture/repo")];
    let deadline = {
        let mut shared = handle.shared();
        let tracked = shared.track(&selected[0].repository, &selected[0].name, 0, None);
        tracked.local = Some(Arc::new(scan::Local::default()));
        tracked.pending = None;
        tracked.last_poll = Some(Instant::now() - forge::WATCHED_INTERVAL);
        tracked.failures = 2;
        tracked.forge = Forge::Unavailable {
            reason: "temporarily unavailable".into(),
        };
        tracked.next_poll = Instant::now() + forge::interval(true, tracked.failures);
        tracked.next_poll
    };
    // watch() settles the initial board before registering its watch.
    // Settling and `set_watching` alone keep the backoff; `watch()` then
    // brings it forward in `retry_failed_polls`, tested separately.
    handle.settle(&selected, false, handle.shared());
    {
        let mut shared = handle.shared();
        shared.set_watching(true);
        let tracked = &shared.projects[&selected[0].repository];
        assert!(!tracked.poll_requested);
        assert_eq!(tracked.next_poll, deadline);
    }
    handle
        .shared()
        .projects
        .get_mut(&selected[0].repository)
        .unwrap()
        .failures = 0;
    handle.settle(&selected, false, handle.shared());
    assert!(handle.shared().projects[&selected[0].repository].poll_requested);
}

#[test]
fn signals_keep_a_notification_sent_before_the_wait() {
    let signal = Signal::default();
    let observed = signal.observe().unwrap();
    signal.notify();
    let started = Instant::now();
    signal.wait(observed, Duration::from_secs(10));
    assert!(started.elapsed() < Duration::from_secs(5));
    signal.stop();
    assert_eq!(signal.observe(), None);
}

#[test]
fn a_pause_outlasts_notifications_but_not_a_stop() {
    let signal = Signal::default();
    signal.notify();
    let until = Instant::now() + Duration::from_millis(50);
    std::thread::scope(|scope| {
        scope.spawn(|| signal.notify());
        signal.pause_until(until);
    });
    assert!(Instant::now() >= until);

    let started = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| signal.stop());
        signal.pause_until(started + Duration::from_secs(60));
    });
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[test]
fn watchers_keep_only_the_latest_pending_board_revision() {
    let host = super::super::service::test_host();
    let board = |generated_at_unix_ms, stale_after_days| Board {
        generated_at_unix_ms,
        stale_after_days,
        projects: Vec::new(),
        items: Vec::new(),
        linear_unavailable: None,
    };
    // Everything a queue was sent; `pop` blocks while one is open.
    let received = |delivery: &DeliveryQueue| {
        delivery.close_after_drain();
        std::iter::from_fn(|| delivery.pop())
            .map(|outbound| match outbound.into_message() {
                ServerMessage::WorkBoard { revision, board } => (revision, board.stale_after_days),
                message => panic!("unexpected {message:?}"),
            })
            .collect::<Vec<_>>()
    };
    let first = Arc::new(DeliveryQueue::new(1, 16));
    let second = Arc::new(DeliveryQueue::new(2, 16));
    let gone = Arc::new(DeliveryQueue::new(3, 16));
    let mut publication = Publication::default();
    publication.watchers.insert(1, Arc::downgrade(&first));
    publication.watchers.insert(2, Arc::downgrade(&second));
    publication.watchers.insert(3, Arc::downgrade(&gone));
    drop(gone);

    let now = Instant::now();
    publication.offer(&host, &board(1, 7), None, now);
    assert!(!publication.watchers.contains_key(&3));
    // Only the clock moved: nothing to send.
    publication.offer(&host, &board(2, 7), None, now);
    // A subscriber's own board is its answer, not a push.
    publication.offer(&host, &board(3, 14), Some(1), now);
    assert_eq!(publication.revision, 2);
    assert_eq!(received(&first), [(1, 7)]);
    assert_eq!(received(&second), [(2, 14)]);
}

/// Each poll reads the same facts again, which a window only needs to hear of
/// now and then; what is new it hears at once.
#[test]
fn facts_only_read_again_are_sent_now_and_then() {
    let host = super::super::service::test_host();
    let board = |read_at, error: Option<&str>| Board {
        generated_at_unix_ms: read_at,
        stale_after_days: 7,
        projects: vec![crate::work::Project {
            repository: "/repo/.git".into(),
            name: "repo".into(),
            root: None,
            base: None,
            scanned_at_unix_ms: Some(read_at),
            scan_error: None,
            forge: Forge::Synced {
                at_unix_ms: read_at,
                error: error.map(str::to_owned),
            },
        }],
        items: Vec::new(),
        linear_unavailable: None,
    };
    let mut publication = Publication::default();
    let start = Instant::now();
    let after = |seconds| start + Duration::from_secs(seconds);
    assert_eq!(publication.offer(&host, &board(1, None), None, start), None);
    assert_eq!(publication.revision, 1);

    let wait = publication.offer(&host, &board(2, None), None, after(20));
    assert_eq!(wait, Some(CONFIRMED_AGAIN - Duration::from_secs(20)));
    assert_eq!(publication.revision, 1);

    let changed = board(3, Some("no network"));
    assert_eq!(publication.offer(&host, &changed, None, after(30)), None);
    assert_eq!(publication.revision, 2);

    // The wait runs from the last board sent, whatever it was sent for, and
    // the board that ends it carries the latest reads.
    let read_again = board(4, Some("no network"));
    let due = after(30) + CONFIRMED_AGAIN;
    assert_eq!(
        publication.offer(&host, &read_again, None, after(31)),
        Some(CONFIRMED_AGAIN - Duration::from_secs(1))
    );
    assert_eq!(publication.offer(&host, &read_again, None, due), None);
    assert_eq!(publication.revision, 3);
    assert_eq!(publication.offer(&host, &read_again, None, due), None);
    assert_eq!(publication.revision, 3, "nothing was read since");
}

#[test]
fn opposite_pin_writes_publish_a_new_revision_even_when_the_board_is_unchanged() {
    let host = super::super::service::test_host();
    let handle = polling_handle();
    let directory = tempfile::tempdir().unwrap();
    *handle.0.store.lock().unwrap() =
        Some(store::Store::open(&directory.path().join("work.sqlite3")).unwrap());
    let selected = [test_project("/repo")];
    let now = Instant::now();
    track_polled(
        &mut handle.shared(),
        vec![polled_worktree("/repo/feature", now, None)],
        now,
    );
    let assemble = || {
        let mut board = handle.assemble(&host, &selected);
        board.generated_at_unix_ms = 0;
        board
    };
    let original = assemble();
    let item = &original.items[0];
    assert!(!item.pinned);
    handle
        .publication()
        .offer(&host, &original, None, Instant::now());

    let first = Arc::new(DeliveryQueue::new(1, 16));
    let second = Arc::new(DeliveryQueue::new(2, 16));
    {
        let mut publication = handle.publication();
        publication.watchers.insert(1, Arc::downgrade(&first));
        publication.watchers.insert(2, Arc::downgrade(&second));
    }
    let pin = |column| {
        handle
            .save_pin(item.clone(), column, original.stale_after_days)
            .unwrap()
            .1
    };
    assert_eq!(pin(Some(Column::InReview)), 1);
    assert_eq!(pin(None), 1);

    let final_board = assemble();
    assert_eq!(final_board, original);
    {
        let mut publication = handle.publication();
        publication.offer(&host, &final_board, None, Instant::now());
        publication.offer(&host, &final_board, None, Instant::now());
        assert_eq!(publication.revision, 2);
    }
    for delivery in [first, second] {
        delivery.close_after_drain();
        assert!(matches!(
            delivery.pop().unwrap().into_message(),
            ServerMessage::WorkBoard { revision: 2, board } if *board == original
        ));
        assert!(delivery.pop().is_none());
    }
}

#[test]
fn pins_outlive_their_card_only_until_git_and_the_forge_disagree() {
    let mut tracked = Tracked::new("repo".into(), 0, forge::Listings::default());
    assert!(tracked.live_pin("branch:gone"), "nothing is known yet");
    let mut local = scan::Local::default();
    local.worktrees.push(scan::Worktree {
        id: WorktreeId::new(),
        path: "/repo".into(),
        primary: true,
        locked: false,
        created_at_unix_ms: None,
        branch: Some("checked-out".into()),
        head: None,
        comparison: None,
        dirty: None,
        link: None,
        error: None,
        status_read_at: None,
        status_asked_at: Duration::ZERO,
    });
    // A branch between worktrees keeps its pin until its pull request
    // finishes.
    local
        .branch_names
        .extend(["checked-out", "open", "draft", "merged", "switched-away"].map(String::from));
    tracked.local = Some(Arc::new(local));
    let pull_request = |branch: &str, state: &str, draft: bool| {
        serde_json::from_value(serde_json::json!({
            "number": 1,
            "title": branch,
            "state": state,
            "isDraft": draft,
            "headRefName": branch,
            "headRefOid": "oid",
            "baseRefName": "main",
            "updatedAt": "2026-10-01T00:00:00Z",
            "url": "https://github.com/me/repo/pull/1",
        }))
        .unwrap()
    };
    tracked.snapshot = Some(Arc::new(forge::Snapshot {
        repository: crate::github::GitHubRepoKey::new("github.com", None, "me", "repo").unwrap(),
        remotes: Vec::new(),
        pull_requests: vec![
            pull_request("open", "OPEN", false),
            pull_request("draft", "CLOSED", true),
            pull_request("merged", "MERGED", false),
        ],
        others: BTreeMap::new(),
        read: None,
        others_read: BTreeMap::new(),
        validator: None,
    }));
    assert!(tracked.live_pin("branch:checked-out"));
    assert!(tracked.live_pin("branch:open"));
    assert!(tracked.live_pin("branch:draft"));
    assert!(!tracked.live_pin("branch:merged"));
    assert!(tracked.live_pin("branch:switched-away"));
    assert!(tracked.live_pin("branch:open:1"));
    assert!(!tracked.live_pin("branch:open:2"));
    assert!(!tracked.live_pin("branch:gone"));
    assert!(tracked.live_pin("worktree:/repo"));
    assert!(!tracked.live_pin("worktree:/repo/.worktrees/gone"));
    assert!(tracked.live_pin("unknown-layout"));
}

fn polled_worktree(path: &str, read: Instant, modified: Option<u64>) -> scan::Worktree {
    scan::Worktree {
        id: WorktreeId::new(),
        path: path.into(),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
        branch: None,
        head: None,
        comparison: None,
        dirty: Some(crate::work::Dirty {
            paths: u32::from(modified.is_some()),
            conflicted: 0,
            newest_modified_at_unix_ms: modified,
        }),
        link: None,
        error: None,
        status_read_at: Some(read),
        status_asked_at: steady_now(),
    }
}

/// One whose status was last asked for at `asked`, by the steady clock. By the
/// one that stops while the computer sleeps, that was only just now.
fn asked_worktree(path: &str, asked: Duration, modified: Option<u64>) -> scan::Worktree {
    scan::Worktree {
        status_asked_at: asked,
        ..polled_worktree(path, Instant::now(), modified)
    }
}

fn track_polled(
    shared: &mut Shared,
    worktrees: Vec<scan::Worktree>,
    last_scan: Instant,
) -> &mut Tracked {
    let mut local = scan::Local::default();
    local.worktrees = worktrees;
    let tracked = shared.track(Path::new("/repo"), "repo", 0, None);
    tracked.local = Some(Arc::new(local));
    tracked.last_scan = Some(last_scan);
    tracked.pending = None;
    tracked
}

#[test]
fn a_project_whose_bookkeeping_is_not_watched_polls_only_its_due_worktrees() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    // One checkout was edited an hour ago, one is being edited now,
    // another has a live session, and the rest of a large project sits
    // untouched, most of it read more recently. An hour-old edit still
    // places the card in Active, but only a live session or a fresh edit
    // earns the short fallback polling cadence.
    let edited = polled_worktree(
        "/repo/.worktrees/edited",
        start,
        Some(now_unix_ms() - 60 * 60 * 1000),
    );
    let editing = polled_worktree("/repo/.worktrees/editing", start, Some(now_unix_ms()));
    let session = polled_worktree("/repo/.worktrees/session", start, None);
    let nearly_due = polled_worktree("/repo/.worktrees/nearly-due", start, None);
    let quiet = (0..300)
        .map(|index| polled_worktree(&format!("/repo/.worktrees/quiet-{index}"), at(94), None))
        .collect::<Vec<_>>();
    shared
        .session_activity
        .insert(session.path.clone(), now_unix_ms());
    let worktrees = [
        edited.clone(),
        editing.clone(),
        session.clone(),
        nearly_due.clone(),
    ]
    .into_iter()
    .chain(quiet)
    .collect();
    track_polled(&mut shared, worktrees, at(94));
    let tracked = &shared.projects[Path::new("/repo")];

    assert_eq!(
        shared.next_poll(tracked),
        Some(at(15)),
        "the next poll is the earliest worktree's"
    );
    let due = |now| {
        shared
            .due_polls(tracked, now)
            .map(|change| change.worktrees)
    };
    assert_eq!(due(at(14)), None);
    assert_eq!(
        due(at(15)),
        Some(BTreeSet::from([editing.id, session.id])),
        "an hour-old edit does not earn the short polling cadence"
    );
    assert_eq!(
        due(at(110)),
        Some(BTreeSet::from([
            edited.id,
            editing.id,
            session.id,
            nearly_due.id
        ])),
        "idle worktrees due in the next active interval join one scan"
    );
    assert!(!shared.due_polls(tracked, at(110)).unwrap().topology);
    // The quiet worktrees still come due at the idle cadence, with the
    // worktree list.
    let idle = shared.due_polls(tracked, at(94) + IDLE_POLL).unwrap();
    assert_eq!(idle.worktrees.len(), 304);
    assert!(idle.topology);
}

#[test]
fn a_project_that_just_lost_a_watch_waits_before_it_reads_every_worktree() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = Instant::now();
    let lost = start + 10 * IDLE_POLL;
    let quiet = polled_worktree("/repo/quiet", start, None);
    let session = polled_worktree("/repo/session", start, None);
    shared
        .session_activity
        .insert(session.path.clone(), now_unix_ms());
    track_polled(&mut shared, vec![quiet.clone(), session.clone()], start).watched_until =
        Some(lost);
    let tracked = &shared.projects[Path::new("/repo")];
    let due = |now| {
        let change = shared.due_polls(tracked, now).unwrap();
        (change.worktrees, change.topology)
    };
    // Only the one being worked in is likely to have changed.
    assert_eq!(due(lost), (BTreeSet::from([session.id]), false));
    assert_eq!(
        due(lost + IDLE_POLL),
        (BTreeSet::from([session.id, quiet.id]), true)
    );
}

#[test]
fn a_project_whose_bookkeeping_is_watched_polls_nothing_while_idle() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = Instant::now();
    // Hundreds of worktrees, every one watched for Git's bookkeeping
    // alone, some dirty from edits long finished.
    let worktrees = (0..800)
        .map(|index| {
            let modified = (index % 10 == 0).then(|| now_unix_ms() - 24 * 60 * 60 * 1000);
            polled_worktree(&format!("/repo/.worktrees/w{index}"), start, modified)
        })
        .collect::<Vec<_>>();
    let unwatched = worktrees.iter().map(|worktree| worktree.id).collect();
    track_polled(&mut shared, worktrees, start).unwatched = Some(unwatched);
    let tracked = &shared.projects[Path::new("/repo")];
    assert_eq!(shared.next_poll(tracked), None, "no Git on a timer");
    assert_eq!(shared.until_scan(start), None);
    shared.queue_polls(start + Duration::from_secs(24 * 60 * 60));
    assert!(shared.projects[Path::new("/repo")].pending.is_none());
}

#[test]
fn an_unwatched_worktree_polls_only_while_something_may_change_it() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = Instant::now();
    let session = polled_worktree("/repo/session", start, None);
    let editing = polled_worktree("/repo/editing", start, Some(now_unix_ms()));
    // Its files are watched, so its edits arrive as events.
    let watched = polled_worktree("/repo/watched", start, Some(now_unix_ms()));
    let quiet = polled_worktree("/repo/quiet", start, None);
    shared
        .session_activity
        .insert(session.path.clone(), now_unix_ms());
    let unwatched = BTreeSet::from([session.id, editing.id, quiet.id]);
    track_polled(
        &mut shared,
        vec![session.clone(), editing.clone(), watched, quiet],
        start,
    )
    .unwatched = Some(unwatched);
    let tracked = &shared.projects[Path::new("/repo")];
    assert_eq!(shared.next_poll(tracked), Some(start + ACTIVE_POLL));
    let due = shared.due_polls(tracked, start + ACTIVE_POLL).unwrap();
    assert_eq!(due.worktrees, BTreeSet::from([session.id, editing.id]));
    assert!(!due.topology, "the watcher reports the worktree list");
}

#[test]
fn a_window_watching_the_board_reads_long_unread_worktrees_once() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = steady_now();
    let long_unread = asked_worktree("/repo/long-unread", start, None);
    let recent = asked_worktree("/repo/recent", start + STALE_SOONEST, None);
    let watched = asked_worktree("/repo/watched", start, None);
    let unwatched = BTreeSet::from([long_unread.id, recent.id]);
    track_polled(
        &mut shared,
        vec![long_unread.clone(), recent, watched],
        Instant::now(),
    )
    .unwatched = Some(unwatched);
    assert!(shared.read_stale(start + STALE_SOONEST));
    assert_eq!(
        shared.projects[Path::new("/repo")]
            .pending
            .as_ref()
            .map(|change| change.worktrees.clone()),
        Some(BTreeSet::from([long_unread.id]))
    );
}

#[test]
fn someone_looking_while_a_watch_is_restored_has_stale_worktrees_read() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = steady_now();
    let stale = asked_worktree("/repo/stale", start, None);
    let recent = asked_worktree("/repo/recent", start + STALE_SOONEST, None);
    track_polled(&mut shared, vec![stale.clone(), recent], Instant::now()).watched_until =
        Some(Instant::now());
    assert!(shared.read_stale(start + STALE_SOONEST));
    assert_eq!(
        shared.projects[Path::new("/repo")]
            .pending
            .as_ref()
            .map(|change| change.worktrees.clone()),
        Some(BTreeSet::from([stale.id]))
    );
}

#[test]
fn a_worktree_left_alone_is_read_again_less_often_when_someone_looks() {
    const HOUR: Duration = Duration::from_secs(60 * 60);
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = steady_now();
    let ago = |time: Duration| Some(now_unix_ms() - u64::try_from(time.as_millis()).unwrap());
    let day = 24 * HOUR;
    let edited = asked_worktree("/repo/edited", start, ago(day));
    let mut made = asked_worktree("/repo/made", start, None);
    made.created_at_unix_ms = ago(day);
    let mut committed = asked_worktree("/repo/committed", start, None);
    committed.created_at_unix_ms = ago(30 * day);
    committed.head = Some(crate::work::Head {
        oid: "a".repeat(40),
        committed_at_unix_ms: ago(day),
    });
    let mut worked = asked_worktree("/repo/worked", start, None);
    worked.created_at_unix_ms = ago(30 * day);
    shared
        .session_activity
        .insert(worked.path.clone(), ago(day).unwrap());
    let mut forgotten = asked_worktree("/repo/forgotten", start, None);
    forgotten.created_at_unix_ms = ago(365 * day);
    let of_a_day = BTreeSet::from([edited.id, made.id, committed.id, worked.id]);
    let mut of_all = of_a_day.clone();
    of_all.insert(forgotten.id);
    track_polled(
        &mut shared,
        vec![edited, made, committed, worked, forgotten],
        Instant::now(),
    )
    .unwatched = Some(of_all.clone());
    let mut asked = |after| {
        shared.read_stale(start + after);
        let tracked = shared.projects.get_mut(Path::new("/repo")).unwrap();
        tracked.pending.take().map(|change| change.worktrees)
    };
    assert_eq!(asked(HOUR), None);
    assert_eq!(asked(2 * HOUR), Some(of_a_day.clone()));
    assert_eq!(asked(STALE_LATEST - HOUR), Some(of_a_day));
    assert_eq!(
        asked(STALE_LATEST),
        Some(of_all),
        "even a forgotten worktree is read again within half a day"
    );
}

#[test]
fn someone_looking_has_stale_worktrees_read_a_few_at_a_time_until_they_leave() {
    let handle = polling_handle();
    let start = steady_now();
    // Each last edited a minute before the one after it in the list, and none
    // so lately that it is polled.
    let count = 3 * STALE_READS;
    let latest = now_unix_ms() - 2 * u64::try_from(LIVE_EDIT.as_millis()).unwrap();
    let worktrees = (0..count)
        .map(|index| {
            let edited = latest - (count - index) as u64 * 60_000;
            asked_worktree(&format!("/repo/w{index}"), start, Some(edited))
        })
        .collect::<Vec<_>>();
    let latest_first = worktrees
        .iter()
        .rev()
        .map(|worktree| worktree.id)
        .collect::<Vec<_>>();
    track_polled(&mut handle.shared(), worktrees, Instant::now()).unwatched =
        Some(latest_first.iter().copied().collect());
    let batch = |index: usize| {
        Some(
            latest_first[index * STALE_READS..][..STALE_READS]
                .iter()
                .copied()
                .collect::<BTreeSet<_>>(),
        )
    };
    let mut scanner = Scanner::default();
    // The scanner's next pass once the spacing has gone by, and the scan it
    // starts, if any, which reads at `at` what it was asked to.
    let mut scan = |at: Duration| {
        handle
            .shared()
            .projects
            .get_mut(Path::new("/repo"))
            .unwrap()
            .last_scan = Some(Instant::now() - SCAN_SPACING);
        scanner.dispatch(&handle);
        let job = handle.0.jobs.state().queue.pop_front()?;
        let read = job.change.worktrees.clone();
        let mut local = (**job.previous.as_ref().unwrap()).clone();
        for worktree in &mut local.worktrees {
            if read.contains(&worktree.id) {
                worktree.status_asked_at = at;
            }
        }
        handle.publish(job, Ok(local));
        Some(read)
    };

    handle.shared().set_watching(true);
    let looked = start + STALE_LATEST;
    assert!(handle.shared().read_stale(looked));
    // A pass while the batch waits for its spacing adds nothing to it.
    assert!(handle.shared().queue_stale());
    assert_eq!(scan(looked + SCAN_SPACING), batch(0));
    assert_eq!(scan(looked + 2 * SCAN_SPACING), batch(1));

    // Nobody looks any more, so the rest wait for someone who does.
    handle.shared().set_watching(false);
    assert_eq!(scan(looked + 3 * SCAN_SPACING), None);
    handle.shared().set_watching(true);
    let again = looked + 4 * SCAN_SPACING;
    assert!(handle.shared().read_stale(again));
    assert_eq!(scan(again + SCAN_SPACING), batch(2));
    assert_eq!(
        scan(again + 2 * SCAN_SPACING),
        None,
        "each is read once for one look"
    );
    assert!(
        handle.shared().projects[Path::new("/repo")]
            .looked_at
            .is_none()
    );
}

#[test]
fn a_stale_worktree_that_cannot_be_read_is_tried_once_for_someone_who_looks() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = steady_now();
    let broken = asked_worktree("/repo/broken", start, None);
    track_polled(&mut shared, vec![broken.clone()], Instant::now()).unwatched =
        Some(BTreeSet::from([broken.id]));
    let looked = start + STALE_SOONEST;
    assert!(shared.read_stale(looked));

    // What a scan leaves of a worktree whose status it could not read.
    let failed = scan::Worktree {
        dirty: None,
        error: Some("Git could not read it".into()),
        status_read_at: None,
        status_asked_at: looked + SCAN_SPACING,
        ..broken.clone()
    };
    track_polled(&mut shared, vec![failed], Instant::now()).unwatched =
        Some(BTreeSet::from([broken.id]));
    assert!(!shared.queue_stale());
    assert!(shared.projects[Path::new("/repo")].looked_at.is_none());
}

#[test]
fn a_project_scanning_when_someone_looks_reads_its_stale_worktrees_after() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = steady_now();
    let stale = asked_worktree("/repo/stale", start, None);
    let tracked = track_polled(&mut shared, vec![stale.clone()], Instant::now());
    tracked.unwatched = Some(BTreeSet::from([stale.id]));
    tracked.scanning = true;

    assert!(!shared.read_stale(start + STALE_SOONEST));
    let tracked = shared.projects.get_mut(Path::new("/repo")).unwrap();
    assert!(tracked.pending.is_none());
    tracked.scanning = false;
    assert!(
        shared.queue_stale(),
        "its worker wakes the scanner when done"
    );
    assert_eq!(
        shared.projects[Path::new("/repo")]
            .pending
            .as_ref()
            .map(|change| change.worktrees.clone()),
        Some(BTreeSet::from([stale.id]))
    );
}

#[test]
fn watched_edits_do_not_postpone_an_unwatched_worktrees_poll() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = Instant::now();
    let watched = polled_worktree("/repo/watched", start, Some(now_unix_ms()));
    let unwatched = polled_worktree("/repo/unwatched", start, None);
    track_polled(&mut shared, vec![watched.clone(), unwatched.clone()], start).covered = false;

    for k in 1..=(IDLE_POLL.as_secs() / SCAN_SPACING.as_secs()) {
        let published = start + SCAN_SPACING * u32::try_from(k).unwrap();
        let tracked = shared.projects.get_mut(Path::new("/repo")).unwrap();
        tracked.last_scan = Some(published);
        let mut local = (**tracked.local.as_ref().unwrap()).clone();
        local
            .worktrees
            .iter_mut()
            .find(|worktree| worktree.id == watched.id)
            .unwrap()
            .status_read_at = Some(published);
        tracked.local = Some(Arc::new(local));

        let tracked = &shared.projects[Path::new("/repo")];
        assert!(
            shared
                .due_polls(tracked, start + IDLE_POLL)
                .unwrap()
                .worktrees
                .contains(&unwatched.id),
            "selective publish {k} must retain the unwatched worktree's deadline"
        );
        assert!(shared.next_poll(tracked) <= Some(start + IDLE_POLL));
    }
}

#[test]
fn a_scanning_project_queues_its_polls_only_after_the_scan_publishes() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = Instant::now();
    let edited = polled_worktree("/repo/edited", start, Some(now_unix_ms()));
    let quiet = polled_worktree("/repo/quiet", start, None);
    shared
        .session_activity
        .insert(edited.path.clone(), now_unix_ms());
    track_polled(&mut shared, vec![edited.clone(), quiet], start).scanning = true;
    let due = start + ACTIVE_POLL;

    // The facts predate the running scan, which may be reading the same
    // worktrees: queuing them now would read them again after it.
    shared.queue_polls(due);
    assert!(shared.projects[Path::new("/repo")].pending.is_none());
    assert_eq!(
        shared.until_scan(due),
        None,
        "its worker wakes the scanner when it is done"
    );

    let tracked = shared.projects.get_mut(Path::new("/repo")).unwrap();
    tracked.scanning = false;
    shared.queue_polls(due);
    assert_eq!(
        shared.projects[Path::new("/repo")]
            .pending
            .as_ref()
            .map(|change| change.worktrees.clone()),
        Some(BTreeSet::from([edited.id]))
    );
}

#[test]
fn a_pending_scan_waits_for_its_spacing_rather_than_the_poll() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let start = Instant::now();
    let edited = polled_worktree("/repo/edited", start, Some(now_unix_ms()));
    shared
        .session_activity
        .insert(edited.path.clone(), now_unix_ms());
    track_polled(&mut shared, vec![edited], start);
    assert_eq!(shared.until_scan(start), Some(ACTIVE_POLL));

    // A poll already queued but held by the spacing must not keep the
    // scanner waking for the overdue poll that queued it.
    let late = start + ACTIVE_POLL + Duration::from_secs(1);
    shared.queue_polls(late);
    let tracked = shared.projects.get_mut(Path::new("/repo")).unwrap();
    tracked.last_scan = Some(start + ACTIVE_POLL);
    assert_eq!(
        shared.until_scan(late),
        Some(SCAN_SPACING - Duration::from_secs(1))
    );
}
#[test]
fn duplicate_invalid_branch_pins_follow_the_exact_checkout() {
    let handle = polling_handle();
    let mut shared = handle.shared();
    let tracked = shared.track(Path::new("/repo/.git"), "repo", 0, None);
    let identity = ":6c65676163792dff";
    let worktree = polled_worktree("/repo/legacy", Instant::now(), None);
    let key = format!("branch:{identity}:{}", worktree.id);
    let mut local = scan::Local::default();
    local.worktrees.push(worktree);
    local.worktrees[0].branch = Some(identity.into());
    tracked.local = Some(Arc::new(local));
    assert!(tracked.live_pin(&key));
    Arc::make_mut(tracked.local.as_mut().unwrap()).worktrees[0].branch =
        Some("legacy-\u{fffd}".into());
    assert!(!tracked.live_pin(&key));
}

#[test]
fn pre_fetch_in_flight_full_scan_does_not_mark_last_full_scan_fresh() {
    let handle = polling_handle();
    let repository = PathBuf::from("/repo");
    let id = {
        let mut shared = handle.shared();
        let tracked = shared.track(&repository, "repo", 0, None);
        tracked.scans_started = 2;
        tracked.scanning = true;
        tracked.last_full_scan = None;
        tracked.fetched_at_scan = tracked.scans_started;
        tracked.id
    };

    let job = |sequence| Job {
        repository: repository.clone(),
        id,
        first: true,
        previous: None,
        change: git_watch::Change::default(),
        full: true,
        in_use: Arc::default(),
        hints: Arc::default(),
        sequence,
    };

    // An in-flight full scan started before the fetch must not make
    // `last_full_scan` fresh when it finishes afterwards.
    handle.publish(job(2), Ok(scan::Local::default()));
    assert!(
        handle.shared().projects[&repository]
            .last_full_scan
            .is_none()
    );

    // A full scan started after the fetch marks `last_full_scan` fresh.
    handle.publish(job(3), Ok(scan::Local::default()));
    assert!(
        handle.shared().projects[&repository]
            .last_full_scan
            .is_some()
    );
}
