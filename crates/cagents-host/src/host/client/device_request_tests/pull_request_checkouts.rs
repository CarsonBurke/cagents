//! A window on another computer cancels a checkout it started here.
use super::{
    repository_changes::{SOON, ask, ended, eventually},
    worktree_creation::{connect, git, isolated},
    *,
};
use crate::{
    control::ControlError,
    device_service::repository_change::{Cancel, Reply as Changed, Request},
    process::CancellationToken,
    repository::{
        ExistingPrCheckoutPlan, ExistingPrCheckoutRequest, Oid, PrCheckoutTracking,
        RepositoryService, ValidatedBranchName,
    },
    worktree_creation,
};
use uuid::Uuid;

const URL: &str = "https://fixture.invalid/owner/repo.git";

/// A pull request whose branch the device has checked out, one commit behind.
struct Reviewed {
    root: PathBuf,
    worktree: PathBuf,
    head: String,
    plan: Box<ExistingPrCheckoutPlan>,
}

impl Reviewed {
    fn new(root: &Path) -> Self {
        let worktree = root.join(".worktrees/feature");
        let remote = root.join("remote.git").display().to_string();
        git(root, &["init", "-q", "--bare", &remote]);
        git(root, &["remote", "add", "origin", URL]);
        let rewrite = format!("url.{remote}.insteadOf");
        git(root, &["config", &rewrite, URL]);
        git(&worktree, &["push", "-q", "-u", "origin", "feature"]);
        std::fs::write(worktree.join("file"), "reviewed\n").unwrap();
        git(&worktree, &["add", "file"]);
        git(&worktree, &["commit", "-q", "-m", "Reviewed"]);
        // By its path, so that the remote's branch here stays behind too.
        git(&worktree, &["push", "-q", &remote, "feature"]);
        let head = git(&worktree, &["rev-parse", "HEAD"]);
        git(&worktree, &["reset", "-q", "--hard", "HEAD~1"]);

        let branch = ValidatedBranchName::parse("feature").unwrap();
        let request = ExistingPrCheckoutRequest {
            repository: root.to_owned(),
            worktree: worktree.clone(),
            branch: branch.clone(),
            head_repository: GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap(),
            head_branch: branch,
            head_branch_deleted: false,
            expected_head: Oid::parse(head.clone()).unwrap(),
            remote: "origin".into(),
            tracking: PrCheckoutTracking::RemoteBranch,
        };
        let plan = RepositoryService::system("git")
            .prepare_existing_pr_checkout(&request, &CancellationToken::new())
            .unwrap();
        Self {
            root: root.to_owned(),
            worktree,
            head,
            plan: Box::new(plan),
        }
    }

    /// Has the first fetch run `script` as it is about to write what it
    /// fetched. The hook writes down its process as it starts, complete once
    /// it is there.
    fn hold_first_fetch(&self, script: &str) {
        use std::os::unix::fs::PermissionsExt;

        let hook = self.root.join(".git/hooks/reference-transaction");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let ran = self.ran().display().to_string();
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\n[ \"$1\" = prepared ] && grep -qF ' refs/cagents/pr-checkout/' || exit 0\n\
                 [ ! -e '{ran}' ] || exit 0\necho $$ > '{ran}.new'\nmv '{ran}.new' '{ran}'\n{script}\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn ran(&self) -> PathBuf {
        self.root.join("hook-ran")
    }

    /// A hook's script that waits for [`Self::let_go`].
    fn until_let_go(&self) -> String {
        format!(
            "tries=0\nwhile [ ! -e '{}' ] && [ $tries -lt 900 ]; do sleep 0.1; tries=$((tries + 1)); done",
            self.root.join("go").display()
        )
    }

    fn let_go(&self) {
        std::fs::write(self.root.join("go"), "").unwrap();
    }

    fn check_out(&self, operation: Uuid) -> Request {
        Request::CheckOut {
            operation,
            plan: self.plan.clone(),
        }
    }

    fn at(&self) -> String {
        git(&self.worktree, &["rev-parse", "HEAD"])
    }

    /// Everything a checkout that never happened must leave as it was.
    fn state(&self) -> (String, String, String, Vec<std::ffi::OsString>) {
        let common = self.root.join(".git");
        let mut entries = [&common, &common.join("worktrees/feature")]
            .into_iter()
            .flat_map(|directory| std::fs::read_dir(directory).unwrap())
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries.sort();
        (
            git(&self.root, &["for-each-ref"]),
            git(&self.worktree, &["status", "--porcelain=v2", "--branch"]),
            std::fs::read_to_string(common.join("config")).unwrap(),
            entries,
        )
    }
}

fn assert_cancelled(result: Result<Changed, ControlError>) {
    assert!(
        matches!(
            &result,
            Err(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message,
                ..
            }) if message.contains("cancelled")
        ),
        "{result:?}"
    );
}

fn assert_checked_out(reviewed: &Reviewed, result: Result<Changed, ControlError>) {
    let Ok(Changed::CheckedOut(receipt)) = result else {
        panic!("expected a finished checkout, got {result:?}");
    };
    assert_eq!(receipt.head().as_str(), reviewed.head);
    assert_eq!(reviewed.at(), reviewed.head);
    assert_eq!(
        std::fs::read_to_string(reviewed.worktree.join("file")).unwrap(),
        "reviewed\n"
    );
}

fn stop_refused(host: &SharedHost) -> bool {
    crate::host::worktree_removal::admit(host, &ClientRequest::Shutdown).is_err()
}

#[test]
fn a_window_cancels_its_checkout_and_nothing_of_it_is_left() {
    isolated(|window| {
        let reviewed = Reviewed::new(&window.root);
        reviewed.hold_first_fetch("exec sleep 90");
        // Reading the state may refresh an index, so it is read twice.
        reviewed.state();
        let before = reviewed.state();
        let host = Arc::clone(&window.host);
        assert!(!stop_refused(&host));
        let operation = Uuid::new_v4();
        std::thread::scope(|scope| {
            let checking_out =
                scope.spawn(|| ask(&mut window.client, &reviewed.check_out(operation), SOON));
            eventually(|| reviewed.ran().exists() || checking_out.is_finished());
            assert!(!checking_out.is_finished());
            assert!(stop_refused(&host), "a stop would cut the checkout short");

            let (mut other, server) = connect(&host, 4);
            assert_eq!(
                ask(&mut other, &Request::Cancel { operation }, SOON).unwrap(),
                Changed::Cancel(Cancel::Stopping)
            );
            assert_cancelled(checking_out.join().unwrap());
            drop(other);
            server.join().unwrap();
        });
        ended(&reviewed.ran());
        assert_eq!(reviewed.state(), before);
        assert!(!reviewed.worktree.join("file").exists());
        assert!(!stop_refused(&host));
    });
}

#[test]
fn a_cancel_that_overtakes_its_checkout_keeps_it_from_starting() {
    isolated(|window| {
        let reviewed = Reviewed::new(&window.root);
        reviewed.hold_first_fetch("exit 0");
        let before = reviewed.at();
        let operation = Uuid::new_v4();
        assert_eq!(
            ask(&mut window.client, &Request::Cancel { operation }, SOON).unwrap(),
            Changed::Cancel(Cancel::NotRunning)
        );
        assert_cancelled(ask(
            &mut window.client,
            &reviewed.check_out(operation),
            SOON,
        ));
        assert!(!reviewed.ran().exists());
        assert_eq!(reviewed.at(), before);
        assert!(!stop_refused(&window.host));
    });
}

#[test]
fn a_cancel_after_its_checkout_finished_takes_nothing_back() {
    isolated(|window| {
        let reviewed = Reviewed::new(&window.root);
        let operation = Uuid::new_v4();
        let result = ask(&mut window.client, &reviewed.check_out(operation), SOON);
        assert_checked_out(&reviewed, result);
        let after = reviewed.state();
        assert_eq!(
            ask(&mut window.client, &Request::Cancel { operation }, SOON).unwrap(),
            Changed::Cancel(Cancel::NotRunning)
        );
        assert_eq!(reviewed.state(), after);
    });
}

/// Each window has a checkout of its own to cancel, also of the same pull
/// request into the same worktree.
#[test]
fn cancelling_one_windows_checkout_leaves_anothers() {
    isolated(|window| {
        let reviewed = Reviewed::new(&window.root);
        reviewed.hold_first_fetch("exec sleep 90");
        let host = Arc::clone(&window.host);
        let operation = Uuid::new_v4();
        std::thread::scope(|scope| {
            let first =
                scope.spawn(|| ask(&mut window.client, &reviewed.check_out(operation), SOON));
            eventually(|| reviewed.ran().exists() || first.is_finished());

            let (mut other, server) = connect(&host, 4);
            let result = ask(&mut other, &reviewed.check_out(Uuid::new_v4()), SOON);
            assert_checked_out(&reviewed, result);
            assert!(!first.is_finished());
            assert!(stop_refused(&host), "the first one still runs");
            assert_eq!(
                ask(&mut other, &Request::Cancel { operation }, SOON).unwrap(),
                Changed::Cancel(Cancel::Stopping)
            );
            assert_cancelled(first.join().unwrap());
            drop(other);
            server.join().unwrap();
        });
        assert_eq!(reviewed.at(), reviewed.head);
    });
}

#[test]
fn a_lost_connection_leaves_its_checkout_to_finish() {
    isolated(|window| {
        let reviewed = Reviewed::new(&window.root);
        reviewed.hold_first_fetch(&reviewed.until_let_go());
        let (mut client, server) = connect(&window.host, 4);
        let lost = ask(
            &mut client,
            &reviewed.check_out(Uuid::new_v4()),
            Duration::from_secs(2),
        );
        assert!(
            matches!(lost, Err(ControlError::ReplyTimeout { .. })),
            "{lost:?}"
        );
        eventually(|| reviewed.ran().exists());
        drop(client);
        // Long enough for a checkout that did end with it to have ended.
        std::thread::sleep(Duration::from_millis(500));
        assert!(stop_refused(&window.host));
        reviewed.let_go();
        server.join().unwrap();
        assert_eq!(reviewed.at(), reviewed.head);
        assert!(!stop_refused(&window.host));
    });
}

/// It can't cancel one, but a stop must not cut it short either.
#[test]
fn an_older_windows_checkout_holds_off_a_stop_too() {
    isolated(|window| {
        let reviewed = Reviewed::new(&window.root);
        reviewed.hold_first_fetch(&reviewed.until_let_go());
        let host = Arc::clone(&window.host);
        let request = worktree_creation::Request::ReconcilePullRequest(reviewed.plan.clone())
            .encode()
            .unwrap();
        std::thread::scope(|scope| {
            let checking_out = scope.spawn(|| window.client.worktree_creation(request, SOON));
            eventually(|| reviewed.ran().exists() || checking_out.is_finished());
            assert!(stop_refused(&host));
            reviewed.let_go();
            let reply = checking_out.join().unwrap().unwrap().unwrap();
            assert!(matches!(
                worktree_creation::Reply::decode(&reply),
                Ok(worktree_creation::Reply::Reconciled(_))
            ));
        });
        assert_eq!(reviewed.at(), reviewed.head);
        assert!(!stop_refused(&host));
    });
}

#[test]
fn an_agent_checks_nothing_out_this_way() {
    isolated(|window| {
        const AGENT: u64 = 4;
        let reviewed = Reviewed::new(&window.root);
        let before = reviewed.at();
        let (mut agent, server) = connect(&window.host, AGENT);
        window
            .host
            .client_standing()
            .lock()
            .agent_clients
            .insert(AGENT, Lineage(TerminalId::new()));
        let denied = ask(&mut agent, &reviewed.check_out(Uuid::new_v4()), SOON);
        assert!(
            matches!(
                denied,
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                })
            ),
            "{denied:?}"
        );
        assert_eq!(reviewed.at(), before);
        assert!(!stop_refused(&window.host));
        drop(agent);
        server.join().unwrap();
    });
}
