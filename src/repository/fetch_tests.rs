use std::{
    fs, io, thread,
    time::{Duration, Instant},
};

use super::test_fixture::git::{git, service};
use super::{
    CancellationToken, ProcessFailureKind, RepositoryError, TrackingState, isolated_git_test,
};
use crate::pinned_process::PinnedProcess;

#[test]
fn fetch_updates_tracking_and_can_prune_deleted_branches() {
    let directory = crate::test_fixture::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "--bare", "-b", "main", "remote.git"]);
    git(root, &["init", "-b", "main", "source"]);
    let source = root.join("source");
    git(&source, &["commit", "--allow-empty", "-m", "initial"]);
    git(&source, &["branch", "obsolete"]);
    git(&source, &["push", "../remote.git", "--all"]);
    git(
        root,
        &["clone", "--origin", "team/upstream", "remote.git", "work"],
    );
    let worktree = root.join("work");
    git(&worktree, &["remote", "add", "other", "../missing.git"]);
    git(
        &worktree,
        &["config", "remotes.backups", "team/upstream other"],
    );
    git(
        &source,
        &["commit", "--allow-empty", "-m", "remote advance"],
    );
    git(&source, &["push", "../remote.git", "main", ":obsolete"]);

    let service = service();
    let cancellation = CancellationToken::new();
    let head = service.resolve_head(&worktree, &cancellation).unwrap();
    let obsolete = "refs/remotes/team/upstream/obsolete";
    let tracking = |behind| TrackingState::Compared {
        upstream: "team/upstream/main".into(),
        ahead: 0,
        behind,
    };
    assert_eq!(
        service.status(&worktree, &cancellation).unwrap().tracking,
        tracking(0)
    );
    service
        .fetch(&worktree, "team/upstream", false, &cancellation)
        .unwrap();
    assert_eq!(
        service.status(&worktree, &cancellation).unwrap().tracking,
        tracking(1)
    );
    assert_eq!(
        service.resolve_head(&worktree, &cancellation).unwrap(),
        head
    );
    assert!(
        service
            .resolve_optional_revision(&worktree, obsolete, &cancellation)
            .unwrap()
            .is_some()
    );

    service
        .fetch(&worktree, "team/upstream", true, &cancellation)
        .unwrap();
    assert!(
        service
            .resolve_optional_revision(&worktree, obsolete, &cancellation)
            .unwrap()
            .is_none()
    );
}

#[test]
fn fetch_preserves_gits_stderr_and_exit_status() {
    let directory = crate::test_fixture::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "main"]);
    git(root, &["remote", "add", "origin", "./missing.git"]);
    let service = service();
    let cancellation = CancellationToken::new();
    let command = service.git_mutation(root, ["fetch", "--no-auto-maintenance", "--", "origin"]);
    let native = service.run(&command, &cancellation).unwrap();
    assert!(!native.success);
    assert!(native.exit_code.is_some());
    assert!(!native.stderr.is_empty());

    let Err(RepositoryError::Process(failure)) =
        service.fetch(root, "origin", false, &cancellation)
    else {
        panic!("expected a Git process failure");
    };
    assert_eq!(failure.kind, ProcessFailureKind::Exit);
    assert_eq!(failure.exit_code, native.exit_code);
    assert_eq!(failure.stderr, native.stderr);
}

#[test]
fn fetch_refuses_a_name_shared_with_a_remote_group() {
    let directory = crate::test_fixture::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "main"]);
    for name in ["origin", "first", "second"] {
        git(root, &["remote", "add", name, "./missing.git"]);
    }
    git(root, &["config", "remotes.origin", "first second"]);

    assert!(matches!(
        service().fetch(root, "origin", false, &CancellationToken::new()),
        Err(RepositoryError::FetchRemoteIsGroup { remote }) if remote == "origin"
    ));
}

#[test]
fn cancelling_fetch_stops_the_transport_and_reaps_git() {
    let Some(_git_fixture) = isolated_git_test(concat!(
        module_path!(),
        "::cancelling_fetch_stops_the_transport_and_reaps_git"
    )) else {
        return;
    };
    let directory = crate::test_fixture::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "--bare", "-b", "main", "remote.git"]);
    git(root, &["init", "-b", "main", "work"]);
    let worktree = root.join("work");
    git(&worktree, &["remote", "add", "origin", "../remote.git"]);
    git(
        &worktree,
        &[
            "config",
            "remote.origin.uploadpack",
            r#"exec /bin/sh -c 'printf "%s\n" "$$" > .git/fetch-ready; exec /bin/sleep 30' fetch-fixture"#,
        ],
    );

    let service = service();
    let cancellation = CancellationToken::new();
    thread::scope(|scope| {
        let fetch = scope.spawn(|| service.fetch(&worktree, "origin", false, &cancellation));
        let ready = worktree.join(".git/fetch-ready");
        let deadline = Instant::now() + Duration::from_secs(10);
        let transport_pid = loop {
            if let Ok(contents) = fs::read_to_string(&ready)
                && let Some(pid) = contents.strip_suffix('\n')
            {
                break pid.parse::<libc::pid_t>().unwrap();
            }
            if fetch.is_finished() || Instant::now() >= deadline {
                cancellation.cancel();
                panic!("fetch transport did not start: {:?}", fetch.join());
            }
            thread::sleep(Duration::from_millis(10));
        };
        // The executor makes Git the leader of the transport's process group.
        // SAFETY: getpgid reads the group of the published child PID.
        let git_pid = unsafe { libc::getpgid(transport_pid) };
        let git = PinnedProcess::open(git_pid as u32);
        let transport = PinnedProcess::open(transport_pid as u32);
        cancellation.cancel();
        let result = fetch.join().unwrap();

        let Err(RepositoryError::Process(failure)) = result else {
            panic!("expected a cancelled Git process, got {result:?}");
        };
        assert_eq!(failure.kind, ProcessFailureKind::Cancelled);
        assert!(failure.started);
        assert_ne!(git_pid, transport_pid);
        let git = git.unwrap();
        assert!(git.exited().unwrap());
        // SAFETY: the null status pointer is valid and WNOHANG never blocks.
        let waited = unsafe { libc::waitpid(git_pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(waited, -1, "Git was left unreaped");
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert!(
            transport
                .unwrap()
                .wait_for_exit(Duration::from_secs(5))
                .unwrap(),
            "fetch left the transport running"
        );
    });
}
