//! A window on another computer creates a worktree here as fully as this
//! computer's own app does, and never loses track of one.
use super::*;
use crate::{
    control::{ControlClient, ControlError},
    host::worktree_creation::Creations,
    repository::{
        CreateWorktreeRequest, WorktreeCreationOutcome, WorktreeInput, WorktreeOperationReport,
        WorktreeOperationState,
    },
    worktree_creation::{Issue, Operation, Progress, Refusal, Reply, Request},
};
use std::os::unix::net::UnixStream;

pub(super) fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(arguments)
        .current_dir(directory)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

pub(super) struct Window {
    pub(super) host: SharedHost,
    pub(super) root: PathBuf,
    pub(super) client: ControlClient,
    server: std::thread::JoinHandle<()>,
}

pub(super) fn connect(host: &SharedHost, id: u64) -> (ControlClient, std::thread::JoinHandle<()>) {
    let (client, peer) = UnixStream::pair().unwrap();
    let host = Arc::clone(host);
    let server = std::thread::spawn(move || super::super::serve_fixture_user(peer, id, host));
    (ControlClient::from_stream(client).unwrap(), server)
}

/// Runs in a namespace of its own; the parent process only starts it.
pub(super) fn isolated(test: impl FnOnce(&mut Window)) {
    let name = std::thread::current().name().unwrap().to_owned();
    let Some(_git) = crate::repository::isolated_git_test(&name) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let (host, root, _) = worktree_fixture(directory.path());
    let (client, server) = connect(&host, 3);
    let mut window = Window {
        host,
        root,
        client,
        server,
    };
    test(&mut window);
    drop(window.client);
    window.server.join().unwrap();
}

fn ask(client: &mut ControlClient, request: &Request) -> Result<Reply, ControlError> {
    let reply = client
        .worktree_creation(request.encode().unwrap(), Duration::from_secs(60))?
        .expect("this daemon creates worktrees for a window");
    Ok(Reply::decode(&reply).unwrap())
}

impl Window {
    fn ask(&mut self, request: &Request) -> Reply {
        ask(&mut self.client, request).unwrap()
    }

    fn resolve(&mut self, branch: &str, base: &str) -> Result<Box<CreateWorktreeRequest>, Refusal> {
        let input = WorktreeInput {
            repository: self.root.clone(),
            input: branch.into(),
            base: base.into(),
            managed_directory: ".worktrees".into(),
            destination: String::new(),
            operation_id: crate::model::OperationId::new(),
        };
        let Reply::Resolved(resolved) = self.ask(&Request::Resolve {
            input,
            consent: None,
        }) else {
            panic!("expected a resolution");
        };
        resolved
    }

    fn create(&mut self, request: &CreateWorktreeRequest) -> WorktreeOperationReport {
        self.create_for(request, None)
    }

    fn create_for(
        &mut self,
        request: &CreateWorktreeRequest,
        issue: Option<Issue>,
    ) -> WorktreeOperationReport {
        let Reply::Progress(mut progress) = self.ask(&Request::Start {
            request: Box::new(request.clone()),
            consent: None,
            issue,
        }) else {
            panic!("expected progress");
        };
        loop {
            match progress {
                Progress::Finished(report) => return *report,
                Progress::Unknown => panic!("the creation was forgotten"),
                Progress::Running(seen) => {
                    let Reply::Progress(next) = self.ask(&Request::Follow {
                        operation: request.operation_id,
                        seen,
                    }) else {
                        panic!("expected progress");
                    };
                    progress = next;
                }
            }
        }
    }
}

fn created(report: &WorktreeOperationReport) -> PathBuf {
    assert_eq!(
        report.state,
        WorktreeOperationState::Created,
        "{}",
        report.detail
    );
    match &report.outcome {
        Some(WorktreeCreationOutcome::Created { worktree, .. }) => worktree.path.clone(),
        outcome => panic!("expected a worktree, got {outcome:?}"),
    }
}

#[test]
fn a_worktree_made_for_a_linear_issue_is_linked_to_it_here() {
    isolated(|window| {
        let request = window.resolve("sam/eng-123", "").unwrap();
        let id = "2b498c52-7dc7-4c76-ad59-dfc488c40111";
        let report = window.create_for(
            &request,
            Some(Issue {
                id: id.into(),
                identifier: "ENG-123".into(),
            }),
        );
        let linked = crate::linear::context::resolve_at(&created(&report)).unwrap();
        assert_eq!(linked.issue_id, id);
    });
}

#[test]
fn a_window_creates_a_worktree_and_any_window_finds_it_in_the_journal() {
    isolated(|window| {
        let request = window.resolve("another", "").unwrap();
        let report = window.create(&request);
        let path = created(&report);
        assert_eq!(path, request.destination);
        assert_eq!(git(&path, &["branch", "--show-current"]), "another");

        // A window whose link dropped before the answer asks again: it is
        // told how that ended rather than starting a second one.
        let again = window.create(&request);
        assert_eq!(again, report);

        let listed = |operations: Vec<Operation>| {
            operations.iter().any(|operation| {
                matches!(operation, Operation::Finished { report: finished, .. }
                    if finished.operation_id == request.operation_id
                        && finished.state == WorktreeOperationState::Created)
            })
        };
        let Reply::Operations(operations) = window.ask(&Request::Operations { settled: true })
        else {
            panic!("expected operations");
        };
        assert!(listed(operations));
        // So does the daemon that replaces this one.
        assert!(listed(Creations::default().operations(true).unwrap()));
    });
}

#[test]
fn a_window_is_told_of_an_unreachable_remote_as_it_would_show_it() {
    isolated(|window| {
        git(
            &window.root,
            &[
                "remote",
                "add",
                "origin",
                "/nonexistent/sk-made-up-key-2024",
            ],
        );
        let request = window.resolve("another", "").unwrap();
        let [warning] = &request.resolution_warnings[..] else {
            panic!("expected one warning: {request:?}");
        };
        let said = String::from_utf8_lossy(&warning.stderr);
        assert!(said.contains("'/nonexistent/[redacted]'"), "{said}");
    });
}

#[test]
fn a_deleted_worktree_can_be_created_again_under_its_name() {
    isolated(|window| {
        let request = window.resolve("another", "").unwrap();
        let path = created(&window.create(&request));
        // While it exists its identity is held, even by a new request.
        let taken = window.resolve("another", "").unwrap_err();
        assert!(matches!(taken, Refusal::Invalid(_)), "{taken:?}");

        git(
            &window.root,
            &["worktree", "remove", "--force", path.to_str().unwrap()],
        );
        git(&window.root, &["branch", "-D", "another"]);
        let request = window.resolve("another", "").unwrap();
        assert_eq!(created(&window.create(&request)), path);
    });
}

#[test]
fn a_refused_input_names_what_to_correct() {
    isolated(|window| {
        let refused = window.resolve("another", "no-such-base").unwrap_err();
        assert!(
            matches!(
                refused,
                Refusal::Invalid(crate::repository::ValidationError::InvalidBase(_))
            ),
            "{refused:?}"
        );
    });
}

#[test]
fn the_dialog_hears_how_far_the_devices_branch_is_from_its_remote_copy() {
    isolated(|window| {
        let root = window.root.clone();
        let branch = git(&root, &["branch", "--show-current"]);
        git(
            &root,
            &[
                "remote",
                "add",
                "origin",
                "https://user:secret@example.invalid/a.git",
            ],
        );
        git(&root, &["commit", "-q", "--allow-empty", "-m", "Theirs"]);
        let copy = format!("refs/remotes/origin/{branch}");
        git(&root, &["update-ref", &copy, "HEAD"]);
        git(&root, &["reset", "-q", "--soft", "HEAD~1"]);

        let reply = window.ask(&Request::Branches { repository: root });
        assert!(!reply.encode().unwrap().contains("secret"));
        let Reply::Branches(branches) = reply else {
            panic!("expected the branches");
        };
        let copy = branches
            .outcome("another", &branch)
            .unwrap()
            .local_copy
            .expect("the remote one is at another commit");
        assert_eq!(copy.remote, format!("origin/{branch}"));
        assert_eq!(
            window.ask(&Request::Compare {
                repository: branches.directory,
                commit: copy.oid,
                with: copy.remote_oid,
            }),
            Reply::Compared {
                ahead: 0,
                behind: 1
            }
        );
    });
}

#[test]
fn the_dialog_reads_and_trusts_the_devices_own_setup() {
    isolated(|window| {
        std::fs::create_dir_all(window.root.join(".cagents")).unwrap();
        std::fs::write(
            window.root.join(".cagents/worktree.toml"),
            "copy = [\"local.env\"]\nsetup = \"true\"\n",
        )
        .unwrap();
        std::fs::write(window.root.join("local.env"), "KEY=1\n").unwrap();
        let project = |window: &mut Window| {
            let Reply::Project(project) = window.ask(&Request::Project {
                repository: window.root.clone(),
            }) else {
                panic!("expected the project");
            };
            assert_eq!(project.managed_directory, ".worktrees/");
            project.setup.unwrap().expect("the setup it defines")
        };
        let setup = project(window);
        assert!(!setup.trusted);
        assert_eq!(
            window.ask(&Request::Trust {
                primary: setup.primary.clone(),
                plan: setup.plan.clone(),
            }),
            Reply::Trusted
        );
        assert!(project(window).trusted);
        for revoked in [true, false] {
            assert_eq!(
                window.ask(&Request::Untrust {
                    primary: setup.primary.clone(),
                }),
                Reply::Untrusted { revoked }
            );
            assert!(!project(window).trusted);
        }
        assert_eq!(
            window.ask(&Request::Trust {
                primary: setup.primary.clone(),
                plan: setup.plan.clone(),
            }),
            Reply::Trusted
        );
        let trusted = project(window);
        assert!(trusted.trusted);

        // The window that asks first sets the worktree up; one that finds the
        // creation later is told that it is done.
        let mut request = window.resolve("another", "").unwrap();
        request.setup_intent = Some(crate::repository::WorktreeSetupIntent {
            primary: Some(trusted.primary.clone()),
            plan: Some(trusted.plan.clone()),
            ..Default::default()
        });
        let path = created(&window.create(&request));
        let prepare = Request::PrepareSetup {
            operation: request.operation_id,
            primary: trusted.primary,
            worktree: path.clone(),
            plan: trusted.plan,
        };
        let mut prepared = || {
            let Reply::SetupPrepared(prepared) = window.ask(&prepare) else {
                panic!("expected the setup");
            };
            prepared
        };
        let first = prepared();
        assert_eq!(first.command.as_deref(), Some("/bin/sh -c 'true'"));
        assert_eq!(
            std::fs::read_to_string(path.join("local.env")).unwrap(),
            "KEY=1\n"
        );
        let second = prepared();
        assert!(second.skipped && second.command.is_none());
    });
}

#[test]
fn an_agent_cannot_create_a_worktree_for_a_window() {
    isolated(|window| {
        const AGENT: u64 = 4;
        let request = window.resolve("another", "").unwrap();
        let (mut agent, server) = connect(&window.host, AGENT);
        window
            .host
            .client_standing()
            .lock()
            .agent_clients
            .insert(AGENT, Lineage(TerminalId::new()));
        for step in [
            Request::Start {
                request: request.clone(),
                consent: None,
                issue: None,
            },
            Request::Operations { settled: true },
        ] {
            let denied = ask(&mut agent, &step).unwrap_err();
            assert!(
                matches!(
                    denied,
                    ControlError::Remote {
                        code: ProtocolErrorCode::PermissionDenied,
                        ..
                    }
                ),
                "{denied:?}"
            );
        }
        drop(agent);
        server.join().unwrap();
        assert!(!request.destination.exists());
    });
}

/// A phone's or a device window's worktree is made in its own request, which
/// can take minutes. It holds off only what would end its Git partway.
#[test]
fn a_worktree_made_for_a_phone_holds_off_a_shutdown_and_nothing_else() {
    isolated(|window| {
        let root = window.root.clone();
        let started = root.join(".git/started");
        let go = root.join(".git/go");
        let ended = root.join(".git/ended");
        std::fs::write(root.join(".gitattributes"), "slow filter=slow\n").unwrap();
        std::fs::write(root.join("slow"), "content\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "slow"]);
        // It ends on its own, so that what waits for it fails and doesn't hang.
        let smudge = format!(
            "cat; : > '{}'; tries=0; while [ ! -e '{}' ] && [ $tries -lt 400 ]; do sleep 0.05; \
             tries=$((tries + 1)); done; : > '{}'",
            started.display(),
            go.display(),
            ended.display()
        );
        git(&root, &["config", "filter.slow.smudge", &smudge]);
        let (mut phone, server) = connect(&window.host, 4);
        std::thread::scope(|scope| {
            let making = scope.spawn(|| {
                phone.device_operation(crate::device_service::Operation::Git {
                    root: root.clone(),
                    operation: GitOperation::CreateWorktree {
                        name: "topic".into(),
                        branch: "topic".into(),
                    },
                })
            });
            while !started.exists() {
                assert!(!making.is_finished(), "{:?}", making.join().unwrap());
                std::thread::sleep(Duration::from_millis(20));
            }
            let refused = process_request(&window.host, USER, ClientRequest::Shutdown).unwrap_err();
            assert!(
                refused.message.contains("still being created"),
                "{refused:?}"
            );
            // The project's own checkout, and a deletion elsewhere, which
            // needs everybody else's requests done.
            window
                .client
                .device_operation(crate::device_service::Operation::Git {
                    root: root.clone(),
                    operation: GitOperation::Status,
                })
                .unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            drop(
                crate::host::worktree_removal::Reservation::install(&window.host, elsewhere.path())
                    .unwrap(),
            );
            assert!(!ended.exists(), "something waited for the creation");

            std::fs::write(&go, "").unwrap();
            making.join().unwrap().unwrap();
        });
        drop(phone);
        server.join().unwrap();
        assert!(root.join(".worktrees/topic/slow").is_file());
        crate::host::worktree_removal::admit(&window.host, &ClientRequest::Shutdown).unwrap();
    });
}

#[test]
fn a_running_creation_holds_off_a_shutdown() {
    isolated(|window| {
        let request = *window.resolve("another", "").unwrap();
        let operation = request.operation_id;
        let creations = window.host.services().worktree_creations();
        creations.run_for_test(request);
        let refused = crate::host::worktree_removal::admit(&window.host, &ClientRequest::Shutdown)
            .unwrap_err();
        assert!(refused.message.contains("still being created"));
        creations.finish_for_test(operation);
        crate::host::worktree_removal::admit(&window.host, &ClientRequest::Shutdown).unwrap();
    });
}
