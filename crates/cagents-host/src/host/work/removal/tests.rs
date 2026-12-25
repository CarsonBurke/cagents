use super::*;
use crate::{
    model::ProjectKind,
    work::{Removal, Request, Response},
    workspace_model::ModelEdit,
};
#[cfg(target_os = "linux")]
use crate::{
    terminal_ipc::ServerMessage,
    workspace_model::{delta::ViewRevision, views},
    worktree_content::Verdict,
};
use std::{process::Command, sync::Arc};

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
        .args(arguments)
        .current_dir(directory)
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A Work board over one repository with linked worktrees `feature`, which
/// has a commit and an untracked file of its own, and `landed`, at main.
struct Fixture {
    host: SharedHost,
    service: super::super::Service,
    repository: PathBuf,
}

impl Fixture {
    fn new(root: &Path) -> Self {
        let repository = root.join("project/repo");
        std::fs::create_dir_all(&repository).unwrap();
        let repository = repository.canonicalize().unwrap();
        git(&repository, &["init", "-q", "-b", "main"]);
        std::fs::write(repository.join(".gitignore"), "build/\n").unwrap();
        std::fs::write(repository.join("readme"), "one\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-q", "-m", "initial"]);
        for (name, branch) in [("feature", "feature"), ("landed", "landed")] {
            git(
                &repository,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    branch,
                    &format!(".worktrees/{name}"),
                ],
            );
        }
        let feature = repository.join(".worktrees/feature");
        std::fs::write(feature.join("readme"), "two\n").unwrap();
        git(&feature, &["commit", "-q", "-am", "feature work"]);
        std::fs::write(feature.join("draft"), "unsaved\n").unwrap();
        std::fs::create_dir(feature.join("build")).unwrap();
        std::fs::write(feature.join("build/output"), "generated\n").unwrap();

        let host = super::super::super::service::test_host();
        let mut registry =
            super::super::super::model::Registry::at(&root.join("data/registry.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "repo".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        host.services()
            .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(registry))));
        let service =
            super::super::Service::start_with(&host, Err("no store in this fixture".into()))
                .unwrap();
        Self {
            host,
            service,
            repository,
        }
    }

    fn process(&self, request: Request) -> Result<Response, String> {
        self.service.handle().process(&self.host, request)
    }

    /// Wait for a scan that starts after a test changes the checkout topology.
    /// An already-running scan may still hold the previous branch names.
    #[cfg(target_os = "linux")]
    fn refresh(&self) {
        let handle = self.service.handle();
        // Under another ordinal the next board would take it for a project
        // closed since, and forget all that is known of it.
        let ordinal = handle.resolve(&self.host, &Scope::All).unwrap()[0].ordinal;
        let sequence = {
            let mut shared = handle.shared();
            let tracked = shared.track(&self.repository, "repo", ordinal, None);
            tracked
                .pending
                .get_or_insert_with(Default::default)
                .merge(super::super::full_change());
            // The watcher may not have told of the test's last change yet.
            tracked.full = true;
            tracked.urgent = true;
            tracked.scans_started + 1
        };
        handle.0.scanner.notify();
        let (shared, _) = handle
            .0
            .updated
            .wait_timeout_while(
                handle.shared(),
                std::time::Duration::from_secs(30),
                |shared| shared.projects[&self.repository].scans < sequence,
            )
            .unwrap();
        assert!(
            shared.projects[&self.repository].scans >= sequence,
            "fixture scan timed out"
        );
        assert_eq!(shared.projects[&self.repository].scan_error, None);
    }

    /// The poll that finds no remotes yet is the last for minutes, so what a
    /// test then says of its pull requests stands.
    #[cfg(target_os = "linux")]
    fn await_poll(&self) {
        let handle = self.service.handle();
        let (shared, waited) = handle
            .0
            .updated
            .wait_timeout_while(
                handle.shared(),
                std::time::Duration::from_secs(30),
                |shared| shared.projects[&self.repository].forge != crate::work::Forge::NotGitHub,
            )
            .unwrap();
        drop(shared);
        assert!(!waited.timed_out(), "the fixture was never polled");
    }

    fn plan(&self, item: &str) -> RemovalPlan {
        match self.process(Request::RemovalPlan {
            scope: Scope::All,
            item: item.into(),
            fetch: false,
        }) {
            Ok(Response::RemovalPlan(plan)) => *plan,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn remove(
        &self,
        item: &str,
        token: &str,
        keep: Keep,
        delete_branch: bool,
    ) -> Result<Removed, String> {
        self.process(Request::Remove(Box::new(Removal {
            scope: Scope::All,
            item: item.into(),
            token: token.into(),
            keep,
            delete_branch,
        })))
        .map(|response| match response {
            Response::Removed(removed) => *removed,
            other => panic!("unexpected {other:?}"),
        })
    }

    fn worktrees(&self) -> String {
        git(&self.repository, &["worktree", "list", "--porcelain"])
    }
}

#[cfg(target_os = "linux")]
const CHILD: &str = "CAGENTS_WORK_REMOVAL_TEST";

/// Runs the test `name` again in a child process with private XDG
/// directories, and returns the fixture root to that child; the parent gets
/// `None` once the child passed. Removal censuses every process of the user,
/// so where unprivileged namespaces allow, the child also gets a PID
/// namespace of its own: an editor the developer has open is none of the
/// fixture's.
#[cfg(target_os = "linux")]
fn isolated(name: &str) -> Option<PathBuf> {
    use crate::{host::fixture_test, process::CommandSpec};
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return Some(PathBuf::from(
            std::env::var_os("CAGENTS_WORK_REMOVAL_ROOT").unwrap(),
        ));
    }
    let directory = fixture_test::root(".tmp", &std::env::temp_dir());
    let root = directory.path();
    std::fs::create_dir(root.join("tmp")).unwrap();
    let namespace = [
        "--user",
        "--map-root-user",
        "--pid",
        "--fork",
        "--mount-proc",
    ];
    let namespaced = Command::new("unshare")
        .args(namespace)
        .arg("true")
        .output()
        .is_ok_and(|output| output.status.success());
    let executable = std::env::current_exe().unwrap();
    let command = if namespaced {
        CommandSpec::new("unshare").args(namespace).arg(executable)
    } else {
        CommandSpec::new(executable)
    };
    let name_in_libtest = format!("host::work::removal::tests::{name}");
    let command = fixture_test::retain_env(fixture_test::exact(command, &name_in_libtest), &[]);
    let command = fixture_test::private_paths(command, root, &root.join("run"))
        .env(CHILD, name)
        .env("CAGENTS_WORK_REMOVAL_ROOT", root)
        .env("TMPDIR", root.join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .timeout(std::time::Duration::from_secs(60));
    let output = fixture_test::run(&command);
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    None
}

#[cfg(target_os = "linux")]
#[test]
fn a_worktree_whose_folder_is_gone_names_a_way_on() {
    let Some(root) = isolated("a_worktree_whose_folder_is_gone_names_a_way_on") else {
        return;
    };
    let fixture = Fixture::new(&root);
    fixture.plan("feature");
    std::fs::remove_dir_all(fixture.repository.join(".worktrees/feature")).unwrap();
    let refused = || {
        fixture
            .process(Request::RemovalPlan {
                scope: Scope::All,
                item: "feature".into(),
                fetch: false,
            })
            .unwrap_err()
    };
    // Whether or not the board has seen it go.
    for seen in [false, true] {
        if seen {
            fixture.refresh();
        }
        let error = refused();
        assert!(error.contains("is gone"), "{error}");
        assert!(error.contains("worktree remove -- "), "{error}");
    }
    // The command isn't given for what it would lose.
    let admin = fixture.repository.join(".git/worktrees/feature");
    std::fs::write(admin.join("MERGE_HEAD"), "").unwrap();
    let error = refused();
    assert!(error.contains("Git still keeps an unfinished"), "{error}");
    assert!(!error.contains("which drops only"), "{error}");
}

#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn a_clearing_plan_leaves_what_a_person_might_miss() {
    let Some(root) = isolated("a_clearing_plan_leaves_what_a_person_might_miss") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let landed = fixture.repository.join(".worktrees/landed");
    let stays = |item: &str| {
        let request = crate::work::PlanClearing {
            scope: Scope::All,
            item: item.into(),
        };
        let handle = fixture.service.handle();
        handle.clearing_plan(&fixture.host, &request).unwrap().stays
    };
    assert_eq!(stays("landed"), None);
    assert!(stays("feature").unwrap().contains("landed nowhere"));

    git(
        &fixture.repository,
        &[
            "worktree",
            "lock",
            "--reason",
            "a container uses it",
            ".worktrees/landed",
        ],
    );
    let planned = fixture
        .process(Request::RemovalPlan {
            scope: Scope::All,
            item: "landed".into(),
            fetch: false,
        })
        .unwrap_err();
    for locked in [stays("landed").unwrap(), planned] {
        assert!(locked.contains("locked: a container uses it."), "{locked}");
        assert!(locked.contains("worktree unlock -- "), "{locked}");
    }
    git(
        &fixture.repository,
        &["worktree", "unlock", ".worktrees/landed"],
    );

    std::fs::create_dir(landed.join("build")).unwrap();
    std::fs::write(landed.join("build/output"), "generated\n").unwrap();
    assert_eq!(stays("landed"), None);
    // The project's own list decides what a tool makes again, and one that
    // can't be read decides nothing.
    const DISPOSABLE: &str = "cagents.cleanupDisposableDirectories";
    git(
        &fixture.repository,
        &["config", "--local", DISPOSABLE, "[]"],
    );
    assert_eq!(
        stays("landed").as_deref(),
        Some("it holds ignored files: build/")
    );
    git(&fixture.repository, &["config", "--local", DISPOSABLE, "x"]);
    assert!(stays("landed").unwrap().contains("can't be read"));
    git(
        &fixture.repository,
        &["config", "--local", "--unset", DISPOSABLE],
    );

    std::fs::write(landed.join("readme"), "half done\n").unwrap();
    git(&landed, &["stash", "push", "-q"]);
    assert_eq!(
        stays("landed").as_deref(),
        Some("it has changes stashed on its branch")
    );
    // Another branch at the same commit has nothing to do with it.
    let feature = fixture.repository.join(".worktrees/feature");
    git(&landed, &["stash", "drop", "-q"]);
    git(&feature, &["stash", "push", "-q", "-u"]);
    git(&landed, &["reset", "-q", "--hard", "feature"]);
    git(&landed, &["reset", "-q", "--hard", "main"]);
    assert_ne!(
        stays("landed").as_deref(),
        Some("it has changes stashed on its branch")
    );
    // Its name gone, the commits the worktree was at tell.
    git(&feature, &["branch", "-m", "feature", "renamed"]);
    assert_eq!(
        stays("landed").as_deref(),
        Some("it has changes stashed on its branch")
    );
    git(&feature, &["branch", "-m", "renamed", "feature"]);
    git(&feature, &["stash", "drop", "-q"]);
    // A scan may have seen the unsaved file, which counts as recent work.
    fixture.refresh();
    assert_eq!(stays("landed"), None);

    let admin = fixture.repository.join(".git/worktrees/landed");
    let store = discards::leave(&admin, &landed, "one");
    assert_eq!(
        stays("landed").as_deref(),
        Some("it keeps 1 discarded file, draft, which can't be put back afterwards")
    );
    std::fs::write(store.join("discard-one/original-paths"), "cut").unwrap();
    let unread = stays("landed").unwrap();
    assert!(unread.contains("can't be read"), "{unread}");
    std::fs::remove_dir_all(store).unwrap();
    assert_eq!(stays("landed"), None);

    let mut resident = Command::new("sleep")
        .arg("30")
        .current_dir(&landed)
        .spawn()
        .unwrap();
    let refusal = stays("landed").unwrap();
    resident.kill().unwrap();
    resident.wait().unwrap();
    assert!(
        refusal.contains(&format!("process {}", resident.id())),
        "{refusal}"
    );
    assert_eq!(stays("landed"), None);
}

/// What the plan of one removal says about the stash, the default branch, open
/// pull requests and ignored folders is what clearing several goes by, and a
/// branch that is still merged into stays.
#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn one_judgement_covers_a_plan_and_a_clearing() {
    let Some(root) = isolated("one_judgement_covers_a_plan_and_a_clearing") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let repository = &fixture.repository;
    let landed = repository.join(".worktrees/landed");
    let handle = fixture.service.handle();
    let judged = || {
        handle
            .judged_removal_plan(&fixture.host, &Scope::All, "landed", false)
            .unwrap()
    };
    let stays = || {
        let request = crate::work::PlanClearing {
            scope: Scope::All,
            item: "landed".into(),
        };
        handle.clearing_plan(&fixture.host, &request).unwrap().stays
    };
    fixture.refresh();
    fixture.await_poll();
    let (_, judgement) = judged();
    assert_eq!(judgement.reasons(), Vec::<String>::new());
    assert!(judgement.disposable.unwrap().contains(&"target".to_owned()));

    std::fs::write(landed.join("readme"), "half done\n").unwrap();
    git(&landed, &["stash", "push", "-q"]);
    let (_, judgement) = judged();
    assert!(judgement.stash.is_some());
    assert_eq!(judgement.stash, stays());
    git(&landed, &["stash", "drop", "-q"]);

    let store = discards::leave(&repository.join(".git/worktrees/landed"), &landed, "one");
    let (_, judgement) = judged();
    assert!(judgement.discarded.is_some());
    assert_eq!(judgement.discarded, stays());
    let copy = store.join("discard-one/0");
    let copies = format!("draft from {}", copy.display());
    assert_eq!(judgement.copies, Some(copies));
    assert_eq!(judgement.reasons(), Vec::<String>::new());
    std::fs::remove_dir_all(store).unwrap();

    // It merged into part-1, which main doesn't have yet, and another pull
    // request merges into it.
    std::fs::write(landed.join("readme"), "done\n").unwrap();
    git(&landed, &["commit", "-q", "-am", "landed work"]);
    let head = git(&landed, &["rev-parse", "HEAD"]);
    git(
        repository,
        &["update-ref", "refs/remotes/origin/part-1", &head],
    );
    fixture.refresh();
    let pull_request = |number: u64, state: &str, branch: &str, oid: &str, base: &str| {
        serde_json::from_value(serde_json::json!({
            "number": number, "title": "A feature", "state": state, "isDraft": false,
            "headRefName": branch, "headRefOid": oid,
            "headRepository": {"name": "app"}, "headRepositoryOwner": {"login": "acme"},
            "baseRefName": base, "baseRepository": null,
            "updatedAt": "2026-10-01T00:00:00Z",
            "url": format!("https://github.example/acme/app/pull/{number}")
        }))
        .unwrap()
    };
    let key = crate::github::GitHubRepoKey::new("github.example", None, "acme", "app").unwrap();
    let snapshot = super::super::forge::Snapshot {
        repository: key.clone(),
        remotes: vec![key],
        pull_requests: vec![
            pull_request(9, "OPEN", "part-3", &"2".repeat(40), "landed"),
            pull_request(8, "MERGED", "part-2", &"3".repeat(40), "landed"),
            pull_request(7, "MERGED", "landed", &head, "part-1"),
        ],
        others: std::collections::BTreeMap::new(),
        read: None,
        others_read: std::collections::BTreeMap::new(),
        validator: None,
    };
    handle
        .shared()
        .projects
        .get_mut(repository)
        .unwrap()
        .snapshot = Some(Arc::new(snapshot));
    let (plan, judgement) = judged();
    assert_eq!(plan.inspection.verdict, Verdict::Landed);
    assert_eq!(
        judgement.elsewhere.as_deref(),
        Some("it landed in origin/part-1, not in the default branch")
    );
    assert_eq!(judgement.elsewhere, stays());
    assert_eq!(judgement.base_of, Some(9));

    let token = plan.inspection.token.unwrap();
    let removed = fixture
        .remove("landed", &token, Keep::Nothing, true)
        .unwrap();
    assert!(!landed.exists());
    assert_eq!(removed.deleted_branch, None);
    assert_eq!(
        removed.branch_error.as_deref(),
        Some("open pull request #9 merges into landed")
    );
    assert_eq!(git(repository, &["rev-parse", "refs/heads/landed"]), head);
}

/// Without GitHub's word a branch may still be merged into, which is said. Who
/// asks for it to go, as somebody without `gh` has to, is obeyed.
#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn unread_pull_requests_are_named_but_hold_no_branch() {
    let Some(root) = isolated("unread_pull_requests_are_named_but_hold_no_branch") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let handle = fixture.service.handle();
    fixture.refresh();
    fixture.await_poll();
    let judged = || {
        handle
            .judged_removal_plan(&fixture.host, &Scope::All, "landed", false)
            .unwrap()
    };
    // Not on GitHub, there are none to read.
    assert_eq!(judged().1.unread, None);
    handle
        .shared()
        .projects
        .get_mut(&fixture.repository)
        .unwrap()
        .forge = crate::work::Forge::Unavailable {
        reason: "gh is not signed in".into(),
    };
    let (plan, judgement) = judged();
    assert_eq!(
        judgement.reasons(),
        ["Its pull requests haven't been read."]
    );
    let token = plan.inspection.token.unwrap();
    let removed = fixture
        .remove("landed", &token, Keep::Nothing, true)
        .unwrap();
    assert_eq!(removed.branch_error, None);
    assert_eq!(removed.deleted_branch.as_deref(), Some("landed"));
}

#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn work_that_landed_in_a_fork_alone_stays() {
    let Some(root) = isolated("work_that_landed_in_a_fork_alone_stays") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let repository = fixture.repository.as_path();
    let landed = repository.join(".worktrees/landed");
    git(
        &landed,
        &["commit", "-q", "--allow-empty", "-m", "a feature"],
    );
    fixture.refresh();
    fixture.await_poll();
    let handle = fixture.service.handle();

    let head = git(&landed, &["rev-parse", "HEAD"]);
    for (remote, owner, tip) in [
        ("origin", "person", head.as_str()),
        ("upstream", "acme", "main"),
    ] {
        let address = format!("https://github.example/{owner}/app.git");
        git(repository, &["remote", "add", remote, &address]);
        let main = format!("refs/remotes/{remote}/main");
        git(repository, &["update-ref", &main, tip]);
    }
    let set_default = |remote: &str| {
        let name = format!("refs/remotes/{remote}/HEAD");
        let main = format!("refs/remotes/{remote}/main");
        git(repository, &["symbolic-ref", &name, &main]);
    };
    // Why it stays when its pull request merged into the repository of `owner`.
    let stays = |owner: &str, base: serde_json::Value| {
        let key = |owner: &str| {
            crate::github::GitHubRepoKey::new("github.example", None, owner, "app").unwrap()
        };
        let pull_request = serde_json::json!({
            "number": 7, "title": "A feature", "state": "MERGED", "isDraft": false,
            "headRefName": "landed", "headRefOid": head,
            "headRepository": {"name": "app"}, "headRepositoryOwner": {"login": "person"},
            "baseRefName": "main", "baseRepository": base,
            "updatedAt": "2026-10-01T00:00:00Z",
            "url": format!("https://github.example/{owner}/app/pull/7")
        });
        let snapshot = super::super::forge::Snapshot {
            repository: key(owner),
            remotes: vec![key("person"), key("acme")],
            pull_requests: vec![serde_json::from_value(pull_request).unwrap()],
            others: std::collections::BTreeMap::new(),
            read: None,
            others_read: std::collections::BTreeMap::new(),
            validator: None,
        };
        handle
            .shared()
            .projects
            .get_mut(repository)
            .unwrap()
            .snapshot = Some(Arc::new(snapshot));
        let subject = handle
            .subject(&fixture.host, &Scope::All, "landed")
            .unwrap();
        let (_, stays) = handle
            .clearing_plan_of(&fixture.host, &subject, &CancellationToken::new())
            .unwrap();
        match stays {
            Some(Stays::Lasting(reason)) => Some(reason),
            // Its commit was made just now, which is all that is in the way.
            Some(Stays::Passing(_)) | None => None,
            Some(Stays::Until(_)) => unreachable!("only the automatic deletion says so"),
        }
    };
    let project = |is_fork: bool, default: &str| serde_json::json!({"isFork": is_fork, "defaultBranchRef": {"name": default}});

    // The person's fork is `origin`, and Git takes its main for the default.
    set_default("origin");
    assert_eq!(
        stays("person", project(true, "main")).unwrap(),
        "its pull request merged into person/app, which is a fork"
    );
    let unknown = stays("acme", serde_json::Value::Null).unwrap();
    assert!(unknown.contains("isn't known yet"), "{unknown}");
    assert_eq!(stays("acme", project(false, "main")), None);
    let other = stays("acme", project(false, "next")).unwrap();
    assert!(other.contains("can't be told"), "{other}");
    std::fs::write(landed.join("note"), "a person's\n").unwrap();
    assert!(stays("acme", project(false, "main")).is_some());
    std::fs::remove_file(landed.join("note")).unwrap();

    set_default("upstream");
    assert_eq!(stays("acme", project(false, "main")), None);
    // The other way round, the fork is `upstream`.
    assert!(
        stays("acme", project(true, "main"))
            .unwrap()
            .contains("which is a fork")
    );

    // One remote leaves nothing to tell apart.
    git(repository, &["remote", "remove", "origin"]);
    assert_eq!(stays("acme", serde_json::Value::Null), None);
}

/// A daemon that is about to stop or to be updated doesn't look, but what it
/// found before still holds.
#[cfg(target_os = "linux")]
#[test]
fn a_look_is_forgotten_only_once_the_setting_is_off() {
    use crate::work::Staying;

    let Some(root) = isolated("a_look_is_forgotten_only_once_the_setting_is_off") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let host = &fixture.host;
    let handle = fixture.service.handle();
    host.services().set_work(Some(handle.clone()));
    let look = || super::super::finished::tests::look(host).unwrap();
    let looked = || match handle.staying().unwrap() {
        Staying::Off => panic!("the setting is on"),
        Staying::NotLooked => false,
        Staying::Left(_) => true,
    };
    let settings = crate::instance::settings_path().unwrap();
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let set = |on: bool| {
        std::fs::write(&settings, format!("delete_finished_worktrees = {on}\n")).unwrap();
    };

    set(true);
    let stopping = |stops| host.lock().unwrap().set_shutting_down(stops);
    stopping(true);
    look();
    assert!(!looked());
    stopping(false);
    look();
    assert!(looked());

    stopping(true);
    look();
    assert!(looked(), "forgotten by a daemon about to stop");
    stopping(false);
    let update = crate::instance::UiUpdateGuard::acquire().unwrap();
    look();
    assert!(looked(), "forgotten during an update");
    drop(update);

    set(false);
    look();
    assert_eq!(handle.staying(), Ok(Staying::Off));
    set(true);
    assert!(!looked(), "kept though the setting was off");
}

#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn a_finished_worktree_goes_only_if_nothing_would_miss_it() {
    let Some(root) = isolated("a_finished_worktree_goes_only_if_nothing_would_miss_it") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let landed = fixture.repository.join(".worktrees/landed");
    let handle = fixture.service.handle();
    let board = handle.board(&fixture.host, &Scope::All, false).unwrap();
    let card = Handle::card(&board, "landed").unwrap();

    // Whoever asks why it is there hears nothing until the setting is on.
    use crate::work::Staying;
    let settings = crate::instance::settings_path().unwrap();
    assert_eq!(handle.staying(), Ok(Staying::Off));
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(&settings, "delete_finished_worktrees = true\n").unwrap();
    assert_eq!(handle.staying(), Ok(Staying::NotLooked));
    std::fs::remove_file(&settings).unwrap();

    let judged = std::cell::Cell::new(0);
    // The daemon stops at this judgement, if it comes to that.
    let stops_at = std::cell::Cell::new(None);
    // How long nobody has been there.
    let passed = std::cell::Cell::new(std::time::Duration::ZERO);
    let remove = |allowed: usize| {
        judged.set(0);
        let cancellation = CancellationToken::new();
        let still = |_: &crate::work::Board, item: &crate::work::Item| {
            assert_eq!(item.key, card.key);
            judged.set(judged.get() + 1);
            if stops_at.get() == Some(judged.get()) {
                cancellation.cancel();
            }
            if judged.get() > allowed {
                return Err("no longer allowed".into());
            }
            Ok(())
        };
        handle.remove_finished(
            &fixture.host,
            &card,
            &landed,
            std::time::SystemTime::now() + passed.get(),
            still,
            &cancellation,
        )
    };
    let stays = |allowed, why: &str| {
        let error = remove(allowed).unwrap_err();
        assert!(error.to_string().contains(why), "{error}");
        assert!(landed.join("readme").exists());
        error
    };

    let error = stays(3, "changed within the last day");
    assert!(matches!(error, Stays::Until(_)));
    passed.set(std::time::Duration::from_secs(48 * 60 * 60));
    stays(0, "no longer allowed");
    // Turned off while the worktree was being read.
    let error = stays(1, "no longer allowed");
    assert!(matches!(error, Stays::Lasting(_)));
    assert_eq!(judged.get(), 2);
    // Pinned while it was read once more, right before it would go.
    stays(2, "no longer allowed");
    assert_eq!(judged.get(), 3);
    // The daemon stops before the worktree is read, and after.
    for judgement in [1, 2, 3] {
        stops_at.set(Some(judgement));
        stays(3, "");
        assert_eq!(judged.get(), judgement);
    }
    stops_at.set(None);

    // An agent that isn't running would come back to it.
    let db = rusqlite::Connection::open(root.join("data/registry.sqlite3")).unwrap();
    db.execute(
        "INSERT INTO agents(id,origin,record,closed)
         VALUES('fixture','\"user\"',json_object('directory',?1),0)",
        [landed.to_str().unwrap()],
    )
    .unwrap();
    stays(3, "an agent");
    db.execute("DELETE FROM agents WHERE id='fixture'", [])
        .unwrap();

    let note = landed.join("note");
    std::fs::write(&note, "a person's\n").unwrap();
    let error = stays(3, "would lose");
    assert!(matches!(error, Stays::Lasting(_)));
    std::fs::remove_file(&note).unwrap();
    // A scan may have seen it, and taken it for work done just now.
    fixture.refresh();
    // Only a person who looks may let a folder go for its name alone.
    let build = landed.join("build");
    std::fs::create_dir(&build).unwrap();
    std::fs::write(build.join("poster"), "a person's\n").unwrap();
    let error = stays(3, "nothing shows that a tool made build/");
    assert!(matches!(error, Stays::Lasting(_)));
    std::fs::write(build.join("CACHEDIR.TAG"), "").unwrap();
    std::fs::write(build.join("notes.md"), "a person's\n").unwrap();
    stays(3, "build/notes.md may be somebody's own file");
    // Which folders are disposable in this clone, somebody decided.
    let disposable = "cagents.cleanupDisposableDirectories";
    let config = |arguments: &[&str]| {
        let mut command = vec!["config", "--local"];
        command.extend(arguments);
        git(&fixture.repository, &command)
    };
    config(&[disposable, r#"["build"]"#]);
    stays(2, "no longer allowed");
    config(&["--unset", disposable]);
    std::fs::remove_file(build.join("notes.md")).unwrap();

    // Only the log of this worktree's HEAD knows this commit, and goes with it.
    git(&landed, &["switch", "-q", "--detach"]);
    git(&landed, &["commit", "-q", "--allow-empty", "-m", "an idea"]);
    let idea = git(&landed, &["rev-parse", "HEAD"]);
    git(&landed, &["switch", "-q", "landed"]);
    // A scan in between saw no branch in it.
    fixture.refresh();
    let error = stays(3, "on no branch or tag");
    assert!(matches!(error, Stays::Lasting(_)));
    git(&fixture.repository, &["branch", "idea", &idea]);

    // Nor does anything go that Undo could still put back.
    let admin = fixture.repository.join(".git/worktrees/landed");
    let store = discards::leave(&admin, &landed, "one");
    let error = stays(3, "it keeps 1 discarded file, draft,");
    assert!(matches!(error, Stays::Lasting(_)));
    std::fs::write(store.join("discard-one/original-paths"), "cut").unwrap();
    stays(3, "can't be read");
    std::fs::remove_dir_all(store).unwrap();

    let saved = || {
        let refs = ["for-each-ref", SNAPSHOT_REFS, FINISHED_REFS];
        git(&fixture.repository, &refs)
    };
    // Nothing goes that isn't written down first.
    let state = crate::diagnostics::state_path().unwrap();
    let log = state.with_file_name("deleted-worktrees.log");
    assert!(!log.exists());
    std::fs::create_dir_all(&log).unwrap();
    stays(3, "can't be written down");
    assert_eq!(saved(), "");
    std::fs::remove_dir(&log).unwrap();

    // Refused once both the record and the log are written.
    let lock = fixture.repository.join(".git/config.lock");
    std::fs::write(&lock, "").unwrap();
    stays(3, "Another Git operation");
    assert_eq!(saved(), "");
    std::fs::remove_file(&lock).unwrap();

    // Where Git keeps no log, nothing shows what else was checked out there.
    let commits = fixture.repository.join(".git/worktrees/landed/logs/HEAD");
    let kept = std::fs::read(&commits).unwrap();
    std::fs::remove_file(&commits).unwrap();
    let error = stays(3, "can't be read");
    assert!(matches!(error, Stays::Lasting(_)));
    std::fs::write(&commits, kept).unwrap();

    let head = git(&landed, &["rev-parse", "HEAD"]);
    let removed = remove(3).unwrap();
    assert_eq!(removed.path, landed);
    let log = std::fs::read_to_string(log).unwrap();
    assert!(
        log.ends_with(&format!(
            " deleting {landed:?}, branch \"landed\", last commit {head}\n"
        )),
        "{log}"
    );
    // After the one that Git's lock stopped, and that it stayed.
    assert_eq!(log.lines().count(), 3);
    assert_eq!(removed.deleted_branch, None);
    assert!(!landed.exists());
    assert!(!fixture.worktrees().contains(".worktrees/landed"));
    git(
        &fixture.repository,
        &["rev-parse", "--verify", "refs/heads/landed"],
    );

    // A project that can't be read hides no other.
    let unreadable = root.join("other/repo");
    std::fs::create_dir_all(&unreadable).unwrap();
    agent_execution::registry(&fixture.host)
        .unwrap()
        .lock()
        .unwrap()
        .apply(&ModelEdit::OpenProject {
            repository: unreadable.clone(),
            name: "other".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    let told = || {
        handle
            .finished_deletions(&fixture.host, &Scope::All)
            .unwrap()
    };
    let snapshot = removed.snapshot.unwrap().refname;
    let listing = told();
    assert_eq!(listing.unread, [unreadable]);
    let [deletion] = &listing.deletions[..] else {
        panic!("unexpected {listing:?}");
    };
    assert_eq!(deletion.project, fixture.repository);
    assert_eq!(deletion.path, landed);
    assert_eq!(deletion.branch.as_deref(), Some("landed"));
    assert_eq!(deletion.snapshot, snapshot);
    assert!(snapshot.starts_with(FINISHED_REFS), "{snapshot}");
    git(&fixture.repository, &["config", "trailer.separators", "="]);
    // Listing every project would fail on the one that can't be read.
    let scope = Scope::Project(fixture.repository.clone());
    let Ok(Response::Snapshots(listed)) = fixture.process(Request::Snapshots { scope }) else {
        panic!("no snapshot listing");
    };
    let [listed] = &listed[..] else {
        panic!("unexpected {listed:?}");
    };
    assert_eq!(listed.refname, snapshot);
    assert_eq!(listed.worktree.as_deref(), Some(landed.as_path()));

    // Brought back, it is there to stay.
    let request = crate::work::Restore {
        project: fixture.repository.clone(),
        snapshot,
    };
    let restored = restore::restore(&request, &CancellationToken::new()).unwrap();
    assert_eq!(restored.path, landed);
    assert_eq!(restored.branch.as_deref(), Some("landed"));
    assert_eq!(git(&landed, &["status", "--porcelain"]), "");
    // Nor does the unreadable project keep the records from being settled.
    handle
        .settle_finished(&fixture.host, &CancellationToken::new())
        .unwrap();
    assert!(saved().contains(FINISHED_REFS), "it was brought back");
    assert_eq!(told().deletions, []);
    fixture.refresh();
    stays(3, "deleted before and is back");
}

#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn a_write_in_an_ignored_folder_after_the_check_stops_it() {
    let Some(root) = isolated("a_write_in_an_ignored_folder_after_the_check_stops_it") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let landed = fixture.repository.join(".worktrees/landed");
    let output = landed.join("build/output");
    std::fs::create_dir(landed.join("build")).unwrap();
    std::fs::write(&output, "one\n").unwrap();
    let handle = fixture.service.handle();
    let subject = handle
        .subject(&fixture.host, &Scope::All, "landed")
        .unwrap();
    let removal = Removal {
        scope: Scope::All,
        item: "landed".into(),
        token: fixture.plan("landed").inspection.token.unwrap(),
        keep: Keep::Nothing,
        delete_branch: false,
    };
    let cancellation = CancellationToken::new();
    let remove = |meanwhile: &dyn Fn()| {
        let allows = || -> Result<_, String> {
            let found = crate::worktree_cleanup::survey(&landed)?;
            meanwhile();
            Ok(found)
        };
        let care = Care::Unattended {
            allows: &allows,
            begins: &|| Ok(()),
            cancellation: &cancellation,
        };
        handle.remove_judged(&fixture.host, &subject, &removal, care)
    };
    let refusal = remove(&|| std::fs::write(&output, "two\n").unwrap()).unwrap_err();
    assert_eq!(refusal, WRITTEN_MEANWHILE);
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "two\n");
    // Nor does a discard made since go with it.
    let admin = fixture.repository.join(".git/worktrees/landed");
    let refusal = remove(&|| drop(discards::leave(&admin, &landed, "late"))).unwrap_err();
    assert!(refusal.contains("1 discarded file, draft,"), "{refusal}");
    assert!(landed.exists());
    std::fs::remove_dir_all(discards::leave(&admin, &landed, "late")).unwrap();
    remove(&|| ()).unwrap();
    assert!(!landed.exists());
}

#[test]
fn discarded_files_are_named_first_few_only_and_readably() {
    let lost = |names: &[&str]| {
        let files = names
            .iter()
            .map(|name| cagents_source_control::DiscardedFile {
                path: crate::repository::RepoPath::parse(name).unwrap(),
                copy: "/copies/0".into(),
            });
        discards::Discards::of(files.collect()).lost()
    };
    assert_eq!(lost(&[]), None);
    let named = |names: &[&str], said: &str| {
        let expected = format!("keeps {said}, which can't be put back afterwards");
        assert_eq!(lost(names), Some(expected));
    };
    // Discarded twice.
    named(&["a", "a"], "1 discarded file, a");
    named(&["b", "a"], "2 discarded files, a and b");
    named(
        &["e", "d", "c", "b", "a"],
        "5 discarded files, a, b, c and 2 more",
    );
    named(&["a\nb"], r"1 discarded file, a\u{a}b");
}

/// The plan has no place for them, so the refusal names them and the way out.
#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn discarded_files_undo_can_put_back_go_only_with_a_discard() {
    let Some(root) = isolated("discarded_files_undo_can_put_back_go_only_with_a_discard") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let landed = fixture.repository.join(".worktrees/landed");
    let admin = fixture.repository.join(".git/worktrees/landed");
    let token = fixture.plan("landed").inspection.token.unwrap();
    discards::leave(&admin, &landed, "one");
    let store = discards::leave(&admin, &landed, "two");
    let refused = |keep| {
        let error = fixture.remove("landed", &token, keep, false).unwrap_err();
        assert!(error.contains("`--discard` removes"), "{error}");
        assert!(landed.join("readme").exists());
        error
    };
    for keep in [Keep::Nothing, Keep::Snapshot] {
        let error = refused(keep);
        assert!(
            error.contains("it keeps 1 discarded file, draft,"),
            "{error}"
        );
        for id in ["one", "two"] {
            let copy = store.join(format!("discard-{id}/0"));
            assert!(
                error.contains(&format!("draft from {}", copy.display())),
                "{error}"
            );
        }
    }
    let paths = store.join("discard-one/original-paths");
    std::fs::write(paths, "cut").unwrap();
    let error = refused(Keep::Nothing);
    assert!(error.contains("can't be read"), "{error}");

    fixture
        .remove("landed", &token, Keep::Discard, false)
        .unwrap();
    assert!(!landed.exists());
}

#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn an_archived_automation_does_not_block_worktree_removal() {
    use crate::{
        agent::Provider,
        agent_execution::{
            Agent, Destination, HostedSession, Origin, Placement, Run, Spec, State, Submit,
            Surface, Target,
        },
        model::{AgentId, RunId, TerminalId},
    };

    let Some(root) = isolated("an_archived_automation_does_not_block_worktree_removal") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let worktree = fixture.repository.join(".worktrees/landed");
    let id = TerminalId::new();
    let session = crate::chat::fresh_session(
        Provider::Claude,
        id,
        worktree.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let agent = Agent {
        id: AgentId::new(),
        name: None,
        origin: Origin::Automation {
            id: uuid::Uuid::new_v4(),
        },
        spec: Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: fixture.repository.clone(),
                directory: worktree.clone(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: Placement::Worktree {
            repository: fixture.repository.clone(),
            path: worktree.clone(),
        },
        session: Some(HostedSession::Chat(session)),
        console: None,
        created_ms: 1,
        closed: false,
    };
    let db = rusqlite::Connection::open(root.join("data/registry.sqlite3")).unwrap();
    let origin = serde_json::to_string(&agent.origin).unwrap();
    db.execute(
        "INSERT INTO agents(id,origin,record,session_id,closed,workspace_visible)
             VALUES(?1,?2,json_set(?3,'$.process_end',?4),?4,0,0)",
        rusqlite::params![
            agent.id.to_string(),
            origin,
            serde_json::to_string(&agent).unwrap(),
            id.to_string()
        ],
    )
    .unwrap();
    let run = Run {
        id: RunId::new(),
        agent: agent.id,
        state: State::Succeeded,
        revision: 3,
        accepted_ms: 1,
        started_ms: Some(2),
        finished_ms: Some(3),
        provider_key: Some("fixture-turn".into()),
        result: Default::default(),
    };
    let request = Submit {
        name: None,
        destination: Destination::New(agent.spec),
        prompt: "Verify the landed checkout".into(),
        idempotency_key: "fixture-automation".into(),
    };
    db.execute(
        "INSERT INTO agent_runs(id,agent,origin,request,state,revision,idempotency_key,record)
         VALUES(?1,?2,?3,?4,'succeeded',?5,?6,?7)",
        rusqlite::params![
            run.id.to_string(),
            run.agent.to_string(),
            origin,
            serde_json::to_string(&request).unwrap(),
            run.revision,
            request.idempotency_key,
            serde_json::to_string(&run).unwrap(),
        ],
    )
    .unwrap();
    drop(db);

    let plan = fixture.plan("landed");
    let token = plan.inspection.token.unwrap();
    let removed = fixture
        .remove("landed", &token, Keep::Nothing, false)
        .unwrap();
    assert_eq!(removed.path, worktree);
    assert!(!worktree.exists());
    assert_eq!(
        crate::host::agent_execution::registry(&fixture.host)
            .unwrap()
            .lock()
            .unwrap()
            .agent_run(run.id)
            .unwrap(),
        run,
    );
}

#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn a_copy_edited_after_the_plan_keeps_its_worktree() {
    let Some(root) = isolated("a_copy_edited_after_the_plan_keeps_its_worktree") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let landed = fixture.repository.join(".worktrees/landed");
    std::fs::write(fixture.repository.join(".git/info/exclude"), ".env\n").unwrap();
    for checkout in [&fixture.repository, &landed] {
        std::fs::write(checkout.join(".env"), "copied").unwrap();
    }
    let plan = || fixture.plan("landed").inspection;
    let judged = plan();
    assert_eq!(judged.ignored_total, 0);

    // An edit on either side leaves the worktree with content of its own.
    for checkout in [&fixture.repository, &landed] {
        std::fs::write(checkout.join(".env"), "edited").unwrap();
        let error = fixture
            .remove(
                "landed",
                judged.token.as_ref().unwrap(),
                Keep::Nothing,
                false,
            )
            .unwrap_err();
        assert_eq!(error, CHANGED);
        assert_eq!(plan().ignored_total, 1);
        std::fs::write(checkout.join(".env"), "copied").unwrap();
    }
    let token = plan().token.unwrap();
    fixture
        .remove("landed", &token, Keep::Nothing, false)
        .unwrap();
    assert!(!landed.exists());
    assert_eq!(
        std::fs::read(fixture.repository.join(".env")).unwrap(),
        b"copied"
    );
}

#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn unsaved_work_is_kept_as_a_snapshot_before_its_worktree_goes() {
    let Some(root) = isolated("unsaved_work_is_kept_as_a_snapshot_before_its_worktree_goes") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let feature = fixture.repository.join(".worktrees/feature");

    let plan = fixture.plan("feature");
    assert_eq!(plan.item, "feature");
    assert_eq!(plan.inspection.path, feature);
    assert!(matches!(
        plan.inspection.verdict,
        Verdict::Unsaved {
            uncommitted: true,
            unreachable: false,
            beyond_snapshot: false
        }
    ));
    assert_eq!(plan.inspection.untracked, 1);
    assert_eq!(plan.inspection.ignored_total, 1);
    let token = plan.inspection.token.clone().unwrap();

    // Neither leaving the work behind nor deleting an unlanded branch is
    // allowed, and a stale token is refused.
    let error = fixture
        .remove("feature", &token, Keep::Nothing, false)
        .unwrap_err();
    assert!(error.contains("unsaved work"), "{error}");
    let error = fixture
        .remove("feature", &token, Keep::Snapshot, true)
        .unwrap_err();
    assert!(error.contains("Only a branch whose work landed"), "{error}");
    let error = fixture
        .remove("feature", "stale", Keep::Snapshot, false)
        .unwrap_err();
    assert_eq!(error, CHANGED);
    assert!(feature.exists());

    // Reading again after a snapshot, and finding a change, keeps hold of the
    // snapshot, so that the refusal can say where it is.
    let request = worktree_content::Request {
        path: feature.clone(),
        targets: Vec::new(),
        merged_head: None,
    };
    let cancellation = CancellationToken::new();
    let reviewed = analysis::inspect(&request, &cancellation)
        .unwrap()
        .token
        .unwrap();
    let mut taken = None;
    let mut confirm = || {
        confirm_content(
            &request,
            &reviewed,
            Keep::Snapshot,
            false,
            true,
            &mut taken,
            &cancellation,
        )
    };
    confirm().unwrap();
    std::fs::write(feature.join("late"), "written since\n").unwrap();
    assert!(matches!(confirm(), Err(ContentError::Changed)));
    std::fs::remove_file(feature.join("late")).unwrap();
    let taken = taken.expect("the snapshot was forgotten");
    git(&feature, &["update-ref", "-d", &taken.refname]);

    // A process inside the worktree refuses the removal.
    let mut resident = Command::new("sleep")
        .arg("30")
        .current_dir(&feature)
        .spawn()
        .unwrap();
    let error = fixture
        .remove("feature", &token, Keep::Snapshot, false)
        .unwrap_err();
    assert!(
        error.contains(&format!("process {}", resident.id())),
        "{error}"
    );
    resident.kill().unwrap();
    resident.wait().unwrap();
    assert!(feature.exists());
    assert!(
        git(&fixture.repository, &["for-each-ref", SNAPSHOT_REFS]).is_empty(),
        "a refused removal keeps no snapshot"
    );

    let removed = fixture
        .remove("feature", &token, Keep::Snapshot, false)
        .unwrap();
    assert_eq!(removed.path, feature);
    assert!(removed.deleted_branch.is_none());
    let snapshot = removed.snapshot.unwrap();
    assert!(!feature.exists());
    assert!(!fixture.worktrees().contains(".worktrees/feature"));
    // The branch stays, and the snapshot restores the unsaved file.
    git(
        &fixture.repository,
        &["rev-parse", "--verify", "refs/heads/feature"],
    );
    assert_eq!(
        git(
            &fixture.repository,
            &["show", &format!("{}^3:draft", snapshot.oid)]
        ),
        "unsaved"
    );

    let Ok(Response::Snapshots(snapshots)) =
        fixture.process(Request::Snapshots { scope: Scope::All })
    else {
        panic!("no snapshot listing");
    };
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].refname, snapshot.refname);
    assert_eq!(snapshots[0].oid, snapshot.oid);
    assert_eq!(snapshots[0].worktree.as_deref(), Some(feature.as_path()));
    assert!(snapshots[0].subject.starts_with("WIP on feature: "));
    assert!(snapshots[0].created_at_unix_ms.is_some());
}

/// No plan names them, so they are kept unasked unless all is to be discarded.
#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn commits_a_landed_worktree_moved_away_from_are_kept_unless_discarded() {
    let Some(root) =
        isolated("commits_a_landed_worktree_moved_away_from_are_kept_unless_discarded")
    else {
        return;
    };
    let fixture = Fixture::new(&root);
    let landed = fixture.repository.join(".worktrees/landed");
    for keep in [Keep::Nothing, Keep::Discard] {
        git(&landed, &["checkout", "-q", "--detach"]);
        let message = format!("{keep:?}");
        git(
            &landed,
            &["commit", "-q", "--allow-empty", "-m", message.as_str()],
        );
        let detached = git(&landed, &["rev-parse", "HEAD"]);
        git(&landed, &["checkout", "-q", "landed"]);
        fixture.refresh();
        let plan = fixture.plan("landed");
        assert_eq!(plan.inspection.verdict, Verdict::Landed);
        let token = plan.inspection.token.unwrap();
        if keep == Keep::Nothing {
            // One that fails leaves no snapshot of what is still there.
            let lock = fixture.repository.join(".git/config.lock");
            std::fs::write(&lock, "").unwrap();
            let error = fixture.remove("landed", &token, keep, false).unwrap_err();
            std::fs::remove_file(&lock).unwrap();
            assert!(error.contains("Another Git operation"), "{error}");
            assert!(!error.contains(SNAPSHOT_REFS), "{error}");
            assert_eq!(git(&landed, &["for-each-ref", SNAPSHOT_REFS]), "");

            let log = fixture.repository.join(".git/worktrees/landed/logs/HEAD");
            let whole = std::fs::read(&log).unwrap();
            std::fs::write(&log, "damaged\n").unwrap();
            let error = fixture.remove("landed", &token, keep, false).unwrap_err();
            std::fs::write(&log, whole).unwrap();
            assert!(error.contains("without anything unsaved in it"), "{error}");
        }
        let removed = fixture.remove("landed", &token, keep, false).unwrap();
        assert!(!landed.exists());
        if keep == Keep::Discard {
            assert_eq!(removed.snapshot, None);
            continue;
        }
        let kept = format!("{}^2^@", removed.snapshot.unwrap().refname);
        let kept = git(&fixture.repository, &["rev-parse", &kept]);
        assert!(kept.lines().any(|commit| commit == detached), "{kept}");
        git(
            &fixture.repository,
            &["worktree", "add", "-q", ".worktrees/landed", "landed"],
        );
    }
}

#[cfg(target_os = "linux")] // Success requires the live checkout-process census.
#[test]
fn a_landed_worktree_goes_with_its_branch() {
    let Some(root) = isolated("a_landed_worktree_goes_with_its_branch") else {
        return;
    };
    let fixture = Fixture::new(&root);
    let landed = fixture.repository.join(".worktrees/landed");
    let scope = views::Scope::Worktree {
        repository: fixture.repository.clone(),
        path: landed.clone(),
    };
    let registry = agent_execution::registry(&fixture.host).unwrap();
    let seeded = registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: Vec::new(),
            closed: Vec::new(),
        })
        .unwrap();
    let revision = seeded.effects.views[0].after.unwrap();
    let watcher = {
        let mut host = fixture.host.lock().unwrap();
        let delivery = host.register_client(1);
        host.subscribe_model(1);
        delivery
    };
    // A packed branch below a ref directory has no loose directory to lock.
    git(&landed, &["branch", "-m", "team/landed"]);
    git(&fixture.repository, &["pack-refs", "--all"]);
    let loose = git(&fixture.repository, &["rev-parse", "--git-common-dir"]);
    let team = fixture.repository.join(loose).join("refs/heads/team");
    let _ = std::fs::remove_dir(&team);
    assert!(!team.exists());
    fixture.refresh();

    let plan = fixture.plan(&landed.display().to_string());
    assert_eq!(plan.inspection.verdict, Verdict::Landed);
    assert_eq!(plan.inspection.branch.as_deref(), Some("team/landed"));
    let token = plan.inspection.token.clone().unwrap();
    plan.permits(Keep::Nothing, true).unwrap();

    // Content changed after the plan: the removal is refused.
    std::fs::write(landed.join("late"), "arrived after the plan\n").unwrap();
    let error = fixture
        .remove("team/landed", &token, Keep::Nothing, true)
        .unwrap_err();
    assert_eq!(error, CHANGED);
    assert_eq!(
        registry.lock().unwrap().view_revision(&scope).unwrap(),
        revision
    );
    std::fs::remove_file(landed.join("late")).unwrap();

    let removed = fixture
        .remove("team/landed", &token, Keep::Nothing, true)
        .unwrap();
    assert_eq!(removed.deleted_branch.as_deref(), Some("team/landed"));
    assert_eq!(removed.branch_error, None);
    assert!(removed.snapshot.is_none());
    assert!(!landed.exists());
    let sequence = seeded.sequence + 1;
    assert_eq!(
        registry.lock().unwrap().view_snapshot(&scope).unwrap(),
        (None, sequence),
    );
    watcher.close_after_drain();
    let ServerMessage::WorkspaceModelEdited {
        sequence: announced,
        effects,
        ..
    } = watcher
        .pop()
        .expect("compacted view was not announced")
        .into_message()
    else {
        panic!("expected a workspace model edit");
    };
    assert_eq!(announced, sequence);
    assert_eq!(
        effects.views,
        [ViewRevision {
            scope,
            before: Some(revision),
            after: None,
        }],
    );
    assert!(
        git(&fixture.repository, &["for-each-ref", "refs/heads/team/"]).is_empty(),
        "the branch is deleted"
    );
    // The primary worktree is never offered for removal.
    let error = fixture
        .process(Request::RemovalPlan {
            scope: Scope::All,
            item: "main".into(),
            fetch: false,
        })
        .unwrap_err();
    assert_eq!(error, "The primary worktree is never removed");
}

#[cfg(target_os = "linux")] // APFS refuses the invalid UTF-8 ref fixture.
#[test]
fn invalid_byte_branch_removal_is_disabled_without_affecting_literal_branch() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let Some(root) =
        isolated("invalid_byte_branch_removal_is_disabled_without_affecting_literal_branch")
    else {
        return;
    };
    let fixture = Fixture::new(&root);
    let raw = OsStr::from_bytes(b"legacy-\xff");
    let renamed = Command::new("git")
        .arg("-C")
        .arg(&fixture.repository)
        .args([
            OsStr::new("branch"),
            OsStr::new("-m"),
            OsStr::new("feature"),
            raw,
        ])
        .output()
        .unwrap();
    assert!(renamed.status.success(), "{renamed:?}");
    git(
        &fixture.repository,
        &["branch", "-m", "landed", "legacy-\u{fffd}"],
    );
    fixture.refresh();
    let result = fixture.process(Request::RemovalPlan {
        scope: Scope::All,
        item: fixture
            .repository
            .join(".worktrees/feature")
            .to_str()
            .unwrap()
            .to_owned(),
        fetch: false,
    });
    assert_eq!(result.unwrap_err(), INVALID_BRANCH_NAME);
    assert_eq!(
        fixture.plan("legacy-\u{fffd}").inspection.branch.as_deref(),
        Some("legacy-\u{fffd}")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn unverified_removal_preserves_the_checkout_and_draft_without_creating_a_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path());
    let feature = fixture.repository.join(".worktrees/feature");
    let plan = fixture.plan("feature");
    let token = plan.inspection.token.unwrap();

    let error = fixture
        .remove("feature", &token, Keep::Snapshot, false)
        .unwrap_err();
    assert_eq!(
        error,
        "macOS cannot verify all process mappings that may hold this worktree"
    );
    assert_eq!(
        std::fs::read_to_string(feature.join("draft")).unwrap(),
        "unsaved\n"
    );
    assert!(fixture.worktrees().contains(".worktrees/feature"));
    assert!(git(&fixture.repository, &["for-each-ref", SNAPSHOT_REFS]).is_empty());
}
