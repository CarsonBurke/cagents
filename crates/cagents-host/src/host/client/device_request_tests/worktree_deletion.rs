//! A person's deletion loses only what they confirmed, however far it gets.
use super::*;
use crate::{
    host::work::removal::{
        deletion::{delete, review},
        discards,
    },
    terminal_ipc::capabilities::{Capabilities, Capability},
    worktree_content::Verdict,
    worktree_deletion::{Confirmed, Content, Deleted, Reply, Request, Review, SessionKind},
};

fn git(directory: &Path, arguments: &[&str]) -> String {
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

struct Fixture {
    host: SharedHost,
    root: PathBuf,
    worktree: PathBuf,
}

/// `None` in the parent, which runs the test again in a namespace of its own.
fn isolated(test: impl FnOnce(Fixture)) {
    let name = std::thread::current().name().unwrap().to_owned();
    let Some(_git) = crate::repository::isolated_git_test(&name) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let (host, root, worktree) = worktree_fixture(directory.path());
    test(Fixture {
        host,
        root,
        worktree,
    });
}

impl Fixture {
    fn review(&self) -> Review {
        review(&self.host, USER, &self.root, &self.worktree).unwrap()
    }

    /// The review that a client gets which offered `capabilities`.
    fn review_offering(&self, capabilities: Capabilities) -> Review {
        use crate::terminal_ipc::{
            ClientEnvelope, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION, ServerEnvelope,
            named::{Frame, NamedEnvelope, Operation},
            read_frame, write_frame,
        };
        let proof = self.host.lock().unwrap().proof().clone();
        let (mut stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        stream
            .set_read_timeout(Some(super::super::HANDSHAKE_TIMEOUT))
            .unwrap();
        let host = Arc::clone(&self.host);
        let server = std::thread::spawn(move || super::super::serve_fixture_user(peer, 3, host));
        let connect = ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(proof.clone()),
                resume: Vec::new(),
            },
        };
        write_frame(&mut stream, &capabilities.with_frame(connect)).unwrap();
        read_frame::<ServerEnvelope>(&mut stream).unwrap().unwrap();
        let ask = Request::Review {
            repository: self.root.clone(),
            path: self.worktree.clone(),
        };
        let ask = NamedEnvelope::new(PROTOCOL_VERSION, 2, proof, Request::CAPABILITY, ask).unwrap();
        write_frame(&mut stream, &ask.wire()).unwrap();
        let answer = FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut stream, Frame::<ServerEnvelope>::decode)
            .unwrap();
        let Some(Frame::Named(answer)) = answer else {
            panic!("expected a review");
        };
        let Reply::Reviewed(review) = answer.decode_payload().unwrap() else {
            panic!("expected a review");
        };
        drop(stream);
        server.join().unwrap();
        *review
    }

    fn confirm(&self, review: &Review) -> Confirmed {
        Confirmed {
            repository: self.root.clone(),
            path: self.worktree.clone(),
            token: review.token().unwrap().to_owned(),
            sessions: review.sessions.clone(),
            discard: review.loses_content(),
            delete_branch: false,
        }
    }

    fn delete(&self, confirmed: &Confirmed) -> Result<Reply, String> {
        delete(&self.host, USER, confirmed)
    }

    fn deleted(&self, confirmed: &Confirmed) -> Deleted {
        match self.delete(confirmed).unwrap() {
            Reply::Deleted(deleted) => *deleted,
            other => panic!("expected a deletion: {other:?}"),
        }
    }

    fn changed(&self, confirmed: &Confirmed) -> String {
        match self.delete(confirmed).unwrap() {
            Reply::Changed { reason } => reason,
            other => panic!("expected a new review to be asked for: {other:?}"),
        }
    }

    fn registered(&self) -> bool {
        git(&self.root, &["worktree", "list", "--porcelain"])
            .lines()
            .any(|line| line.strip_prefix("worktree ").map(Path::new) == Some(&self.worktree))
    }

    fn hosts(&self, id: TerminalId) -> bool {
        self.host.lock().unwrap().terminals.contains_key(&id)
    }

    fn unreserved(&self) -> bool {
        let state = self.host.lock().unwrap();
        state.worktree_removals.lock().unwrap().is_empty()
    }
}

#[test]
fn a_clean_worktree_goes_and_its_branch_stays() {
    isolated(|fixture| {
        let review = fixture.review();
        assert_eq!(review.inspection().unwrap().verdict, Verdict::Landed);
        assert_eq!(review.unpushed, None);
        assert_eq!(review.refusal(), None);

        let deleted = fixture.deleted(&fixture.confirm(&review));
        assert_eq!(deleted.snapshot, None);
        let removed = deleted.worktree.unwrap();
        assert_eq!(removed.path, fixture.worktree);
        assert_eq!(removed.branch.as_deref(), Some("refs/heads/feature"));
        assert!(!fixture.worktree.exists() && !fixture.registered());
        git(&fixture.root, &["rev-parse", "refs/heads/feature"]);
        assert!(fixture.unreserved());
    });
}

#[test]
fn unsaved_work_is_restorable_after_the_deletion() {
    isolated(|fixture| {
        std::fs::write(fixture.worktree.join("tracked"), "one\n").unwrap();
        git(&fixture.worktree, &["add", "."]);
        git(&fixture.worktree, &["commit", "-q", "-m", "tracked"]);
        std::fs::write(fixture.worktree.join("tracked"), "two\n").unwrap();
        std::fs::write(fixture.worktree.join("draft"), "unsaved\n").unwrap();

        let review = fixture.review();
        let inspection = review.inspection().unwrap();
        assert_eq!((inspection.modified, inspection.untracked), (1, 1));
        assert!(!review.loses_content());
        let deleted = fixture.deleted(&fixture.confirm(&review));
        assert!(!fixture.worktree.exists());

        git(&fixture.root, &["switch", "-q", "feature"]);
        let refname = deleted.snapshot.unwrap().refname;
        git(&fixture.root, &["stash", "apply", "--index", &refname]);
        let read = |name| std::fs::read_to_string(fixture.root.join(name)).unwrap();
        assert_eq!(read("tracked"), "two\n");
        assert_eq!(read("draft"), "unsaved\n");
    });
}

/// Makes a commit in the worktree and names it.
fn commit(fixture: &Fixture, message: &str) -> String {
    let arguments = ["commit", "-q", "--allow-empty", "-m", message];
    git(&fixture.worktree, &arguments);
    git(&fixture.worktree, &["rev-parse", "HEAD"])
}

/// Drops all that no ref holds, as Git does in time.
fn forget(fixture: &Fixture) {
    git(
        &fixture.root,
        &["reflog", "expire", "--expire=now", "--all"],
    );
    git(&fixture.root, &["gc", "-q", "--prune=now"]);
}

#[test]
fn commits_left_on_a_detached_head_survive_the_deletion() {
    isolated(|fixture| {
        git(&fixture.worktree, &["checkout", "-q", "--detach"]);
        let left = commit(&fixture, "left behind");
        git(&fixture.worktree, &["checkout", "-q", "feature"]);

        let review = fixture.review();
        assert_eq!(review.inspection().unwrap().verdict, Verdict::Landed);
        let deleted = fixture.deleted(&fixture.confirm(&review));
        assert!(deleted.snapshot.is_some());
        forget(&fixture);
        git(&fixture.root, &["cat-file", "-e", &left]);
    });
}

/// A branch keeps what it moved away from in its own log, which goes with it.
#[test]
fn commits_left_by_a_reset_are_saved_once_the_branch_goes_too() {
    isolated(|fixture| {
        for delete_branch in [false, true] {
            let left = commit(&fixture, "left behind");
            git(&fixture.worktree, &["reset", "-q", "--hard", "main"]);
            let mut confirmed = fixture.confirm(&fixture.review());
            confirmed.delete_branch = delete_branch;
            let deleted = fixture.deleted(&confirmed);
            assert_eq!(deleted.branch_error, None);
            assert_eq!(deleted.snapshot.is_some(), delete_branch);
            if delete_branch {
                forget(&fixture);
            } else {
                git(
                    &fixture.root,
                    &["worktree", "add", "-q", ".worktrees/feature", "feature"],
                );
            }
            git(&fixture.root, &["cat-file", "-e", &left]);
        }
    });
}

#[test]
fn commits_a_missing_worktree_moved_away_from_are_saved() {
    isolated(|fixture| {
        git(&fixture.worktree, &["checkout", "-q", "--detach"]);
        let left = commit(&fixture, "left behind");
        git(&fixture.worktree, &["checkout", "-q", "feature"]);
        std::fs::remove_dir_all(&fixture.worktree).unwrap();

        let deleted = fixture.deleted(&fixture.confirm(&fixture.review()));
        assert!(!fixture.registered());
        forget(&fixture);
        let refname = deleted.snapshot.unwrap().refname;
        let kept = git(&fixture.root, &["rev-parse", &format!("{refname}^2^@")]);
        assert!(kept.lines().any(|commit| commit == left), "{kept}");
        assert_eq!(
            git(&fixture.root, &["diff", "--stat", "feature", &refname]),
            ""
        );
    });
}

#[test]
fn a_log_that_cannot_be_read_keeps_the_worktree() {
    isolated(|fixture| {
        let confirmed = fixture.confirm(&fixture.review());
        let admin = git(&fixture.worktree, &["rev-parse", "--absolute-git-dir"]);
        std::fs::write(Path::new(&admin).join("logs/HEAD"), "damaged\n").unwrap();
        // Said before any session is closed, and still true after.
        let refused = review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();
        for error in [refused, fixture.delete(&confirmed).unwrap_err()] {
            assert!(error.contains("without anything unsaved in it"), "{error}");
        }
        assert!(fixture.worktree.exists() && fixture.registered());
    });
}

/// A review doesn't know yet that the branch goes, and its log with it.
#[test]
fn a_branch_log_that_cannot_be_read_keeps_the_sessions() {
    isolated(|fixture| {
        let session = spawn(&fixture.host, &fixture.worktree).id;
        let log = fixture.root.join(".git/logs/refs/heads/feature");
        std::fs::write(log, "damaged\n").unwrap();
        let mut confirmed = fixture.confirm(&fixture.review());
        confirmed.delete_branch = true;
        let error = fixture.delete(&confirmed).unwrap_err();
        assert!(error.contains("without anything unsaved in it"), "{error}");
        assert!(fixture.worktree.exists() && fixture.hosts(session));
        assert!(fixture.unreserved());

        confirmed.delete_branch = false;
        fixture.deleted(&confirmed);
        assert!(!fixture.worktree.exists() && !fixture.hosts(session));
    });
}

/// It holds what is still there, unless that was unsaved.
#[test]
fn a_deletion_that_fails_leaves_no_needless_snapshot() {
    isolated(|fixture| {
        git(&fixture.worktree, &["checkout", "-q", "--detach"]);
        commit(&fixture, "left behind");
        git(&fixture.worktree, &["checkout", "-q", "feature"]);
        let lock = fixture.root.join(".git/config.lock");
        let fail = || {
            let confirmed = fixture.confirm(&fixture.review());
            std::fs::write(&lock, "").unwrap();
            let error = fixture.delete(&confirmed).unwrap_err();
            std::fs::remove_file(&lock).unwrap();
            assert!(error.contains("Another Git operation"), "{error}");
            error
        };
        let snapshots = || git(&fixture.root, &["for-each-ref", "refs/cagents/snapshots/"]);
        fail();
        assert_eq!(snapshots(), "");
        std::fs::write(fixture.worktree.join("draft"), "unsaved\n").unwrap();
        assert!(fail().contains("What it held is also saved in"));
        assert_eq!(snapshots().lines().count(), 1);
        assert!(fixture.worktree.join("draft").exists() && fixture.registered());
    });
}

#[test]
fn a_file_written_after_the_review_asks_again_and_closes_nothing() {
    isolated(|fixture| {
        let session = spawn(&fixture.host, &fixture.worktree).id;
        let review = fixture.review();
        assert_eq!(review.sessions.len(), 1);
        assert_eq!(review.sessions[0].id, session);
        assert_eq!(review.sessions[0].kind, SessionKind::Terminal);
        assert!(!review.sessions[0].working);
        let confirmed = fixture.confirm(&review);

        std::fs::write(fixture.worktree.join("late"), "new\n").unwrap();
        let reason = fixture.changed(&confirmed);
        assert!(reason.contains("Nothing was deleted"), "{reason}");
        assert!(reason.contains("still writing"), "{reason}");
        assert!(fixture.worktree.join("late").exists() && fixture.registered());
        assert!(fixture.hosts(session));

        // The fresh review is what the second confirmation accepts.
        let deleted = fixture.deleted(&fixture.confirm(&fixture.review()));
        assert!(deleted.snapshot.is_some());
        assert!(!fixture.worktree.exists() && !fixture.hosts(session));
        assert!(fixture.unreserved());
    });
}

/// Work accepted for a new agent in `directory`.
fn accept_agent(fixture: &Fixture, directory: &Path) -> crate::agent_execution::Agent {
    use crate::agent_execution::{Destination, Origin, Spec, Submit, Surface, Target};
    let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
    let mut registry = registry.lock().unwrap();
    registry
        .apply(&crate::workspace_model::ModelEdit::OpenProject {
            repository: fixture.root.clone(),
            name: "Deletion fixture".into(),
            kind: crate::model::ProjectKind::Folder,
        })
        .unwrap();
    let request = Submit {
        name: None,
        destination: Destination::New(Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: Target {
                repository: fixture.root.clone(),
                directory: directory.to_owned(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        }),
        prompt: "Work here".into(),
        idempotency_key: "deletion".into(),
    };
    registry
        .submit_agent(&Origin::User, &request, 1)
        .unwrap()
        .agent
}

/// A daemon stop leaves its agents in place to resume. Nothing runs, but the
/// worktree is where each would.
#[test]
fn a_stopped_agent_is_confirmed_and_closed_with_the_worktree() {
    use crate::agent_execution::HostedSession;
    isolated(|fixture| {
        let agent = accept_agent(&fixture, &fixture.worktree);
        let mut session = crate::chat::fresh_session(
            crate::agent::Provider::Claude,
            TerminalId::new(),
            fixture.worktree.clone(),
            &crate::account::Account::system(crate::agent::Provider::Claude),
        )
        .unwrap();
        session.proof = Some(HostSessionProof {
            host_session_id: HostSessionId::new("device-request-fixture"),
            boot_id: BootId::new("device-request-boot"),
            host_incarnation: HostIncarnation::new("an-earlier-daemon"),
        });
        let source = HostedSession::Chat(session);
        let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
        {
            let mut registry = registry.lock().unwrap();
            registry.bind_agent(agent.id, None, source.clone()).unwrap();
            registry.register_agent_authority(&source).unwrap();
            assert!(registry.stop_agent_process(&source, 2).unwrap());
        }
        let terminal = spawn(&fixture.host, &fixture.worktree).id;

        let review = fixture.review();
        let shown = |id| review.sessions.iter().find(|session| session.id == id);
        assert_eq!(review.sessions.len(), 2);
        assert_eq!(shown(source.id()).unwrap().kind, SessionKind::Chat);
        assert!(!shown(source.id()).unwrap().working);

        let mut unseen = fixture.confirm(&review);
        unseen.sessions.retain(|session| session.id == terminal);
        let reason = fixture.changed(&unseen);
        assert!(reason.contains("Another session"), "{reason}");
        assert!(fixture.hosts(terminal));

        fixture.deleted(&fixture.confirm(&review));
        assert!(!fixture.worktree.exists() && !fixture.hosts(terminal));
        assert!(registry.lock().unwrap().agent(agent.id).unwrap().closed);
    });
}

/// Its session can't be confirmed yet, and nothing closes before that shows.
#[test]
fn an_agent_still_starting_keeps_the_worktree_and_its_sessions() {
    isolated(|fixture| {
        accept_agent(&fixture, &fixture.worktree);
        let terminal = spawn(&fixture.host, &fixture.worktree).id;
        let error = fixture
            .delete(&fixture.confirm(&fixture.review()))
            .unwrap_err();
        assert!(error.contains("An agent is starting"), "{error}");
        assert!(fixture.worktree.exists() && fixture.hosts(terminal));
    });
}

/// The dialog and the plan name the open candidate, so whoever confirms has
/// decided: the worktree goes, and the candidate stays open to read.
#[test]
fn a_confirmed_deletion_takes_a_worktree_an_open_candidate_uses() {
    use crate::host::candidates::tests::file;
    isolated(|fixture| {
        file(
            &fixture.host,
            &fixture.root,
            &fixture.worktree,
            "Use a cache",
        );
        fixture.deleted(&fixture.confirm(&fixture.review()));
        assert!(!fixture.worktree.exists());

        let candidates = fixture.host.services().candidates().unwrap();
        let page = candidates
            .list_filtered(&fixture.host, Default::default(), None, 10)
            .unwrap();
        let candidate = &page.rows[0].candidate;
        assert_eq!(candidate.state, crate::candidates::State::Open);
        assert!(candidate.worktree_gone);
    });
}

/// A precheck has no session to confirm, so nothing closes for it.
#[test]
fn an_automation_check_keeps_the_worktree_and_its_sessions() {
    use crate::automations::{
        Definition, DirectoryIdentity, Precheck, Schedule, SchedulePattern, SessionMode, Trigger,
        When,
    };
    isolated(|fixture| {
        let mut agent = accept_agent(&fixture, &fixture.root).spec;
        let registry = crate::host::agent_execution::registry(&fixture.host).unwrap();
        agent.target.directory = fixture.worktree.clone();
        let definition = Definition {
            name: "Check".into(),
            prompt: "Review".into(),
            agent,
            when: When::Schedule(Schedule {
                pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                timezone: "America/Vancouver".into(),
            }),
            builtin: None,
            visibility: None,
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            precheck: Some(Precheck {
                command: "true".into(),
                timeout_seconds: 5,
            }),
        };
        {
            let mut registry = registry.lock().unwrap();
            let identity = DirectoryIdentity {
                device: 1,
                inode: 1,
            };
            let automation = registry
                .create_automation(definition, 100, identity)
                .unwrap();
            let trigger = Trigger::Manual {
                request: uuid::Uuid::new_v4(),
            };
            registry
                .claim_automation(automation.id, 1, None, trigger, None, true, None, 200)
                .unwrap();
        }
        let terminal = spawn(&fixture.host, &fixture.worktree).id;
        let error = fixture
            .delete(&fixture.confirm(&fixture.review()))
            .unwrap_err();
        assert!(error.contains("An automation run"), "{error}");
        assert!(fixture.worktree.exists() && fixture.hosts(terminal));
    });
}

#[test]
fn a_session_opened_after_the_review_asks_again() {
    isolated(|fixture| {
        let confirmed = fixture.confirm(&fixture.review());
        let session = spawn(&fixture.host, &fixture.worktree).id;
        let reason = fixture.changed(&confirmed);
        assert!(reason.contains("Another session"), "{reason}");
        assert!(fixture.worktree.exists() && fixture.hosts(session));
        assert!(fixture.unreserved());
        fixture.deleted(&fixture.confirm(&fixture.review()));
    });
}

#[test]
fn a_failed_snapshot_deletes_nothing() {
    isolated(|fixture| {
        std::fs::write(fixture.worktree.join("draft"), "unsaved\n").unwrap();
        // Git cannot create a ref below a file.
        std::fs::create_dir_all(fixture.root.join(".git/refs/cagents")).unwrap();
        std::fs::write(fixture.root.join(".git/refs/cagents/snapshots"), "").unwrap();

        let error = fixture
            .delete(&fixture.confirm(&fixture.review()))
            .unwrap_err();
        assert!(error.contains("couldn't be saved first"), "{error}");
        assert!(fixture.worktree.join("draft").exists() && fixture.registered());
        assert!(fixture.unreserved());
    });
}

/// A folder that can't be moved stays, and so does all that is in it.
#[test]
fn a_deletion_that_cannot_take_the_folder_away_deletes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    isolated(|fixture| {
        std::fs::write(fixture.worktree.join("draft"), "unsaved\n").unwrap();
        let parent = fixture.worktree.parent().unwrap();
        let mode = |mode| {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let confirmed = fixture.confirm(&fixture.review());
        mode(0o500);
        if std::fs::write(parent.join("probe"), "").is_ok() {
            mode(0o700);
            eprintln!("skipped: this user writes to read-only directories");
            return;
        }
        let result = fixture.delete(&confirmed);
        mode(0o700);
        let error = result.unwrap_err();
        assert!(error.contains("can't be taken away"), "{error}");
        assert!(fixture.worktree.join("draft").exists() && fixture.registered());
        let refname = error.split_whitespace().last().unwrap();
        assert!(refname.starts_with("refs/cagents/snapshots/"), "{error}");
        assert_eq!(
            git(&fixture.root, &["show", &format!("{refname}^3:draft")]),
            "unsaved"
        );
    });
}

#[test]
fn a_nested_repository_goes_only_when_losing_it_is_confirmed() {
    isolated(|fixture| {
        let nested = fixture.worktree.join("vendor");
        std::fs::create_dir(&nested).unwrap();
        git(&nested, &["init", "-q"]);
        let review = fixture.review();
        assert!(review.loses_content());

        let mut confirmed = fixture.confirm(&review);
        confirmed.discard = false;
        let session = spawn(&fixture.host, &fixture.worktree).id;
        confirmed.sessions = fixture.review().sessions;
        let error = fixture.delete(&confirmed).unwrap_err();
        assert!(error.contains("confirm losing them"), "{error}");
        assert!(nested.exists() && fixture.hosts(session));

        confirmed.discard = true;
        fixture.deleted(&confirmed);
        assert!(!fixture.worktree.exists());
    });
}

#[test]
fn a_blocked_worktree_is_kept_with_its_reason() {
    isolated(|fixture| {
        std::fs::create_dir_all(fixture.root.join(".git/worktrees/feature/rebase-merge")).unwrap();
        let review = fixture.review();
        assert_eq!(review.token(), None);
        assert!(review.refusal().unwrap().contains("in progress"));
    });
}

#[test]
fn a_persons_lock_keeps_the_worktree_and_says_why_and_how_to_lift_it() {
    isolated(|fixture| {
        let confirmed = fixture.confirm(&fixture.review());
        let lock = |reason: &str| {
            git(
                &fixture.root,
                &["worktree", "lock", "--reason", reason, ".worktrees/feature"],
            );
        };
        let unlock = || git(&fixture.root, &["worktree", "unlock", ".worktrees/feature"]);
        let refusal = || review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();

        lock("a container uses it");
        for error in [refusal(), fixture.delete(&confirmed).unwrap_err()] {
            assert!(error.contains("locked: a container uses it."), "{error}");
            assert!(error.contains("worktree unlock -- "), "{error}");
        }
        assert!(fixture.worktree.exists() && fixture.registered());
        unlock();

        // The window that made it may take this one back, so it still hears of
        // it as a review.
        lock("cagents:6f1c1f0e-3a53-4d0c-9d5e-0d6c3f1b2a4a");
        let creating = fixture.review();
        assert_eq!(creating.token(), None);
        let error = creating.refusal().unwrap();
        assert!(error.contains("still creating it"), "{error}");
        unlock();

        fixture.deleted(&confirmed);
    });
}

#[test]
fn a_lock_of_cagents_is_waited_for_and_not_lifted_by_hand() {
    use std::os::fd::AsRawFd;
    isolated(|fixture| {
        let id = "6f1c1f0e-3a53-4d0c-9d5e-0d6c3f1b2a4c";
        let reason = format!("cagents is restoring this worktree ({id})");
        git(
            &fixture.root,
            &[
                "worktree",
                "lock",
                "--reason",
                &reason,
                ".worktrees/feature",
            ],
        );
        let records = fixture.root.join(".git/cagents/removals");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(records.join(id), "damaged").unwrap();
        let refusal = || review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();

        let running = std::fs::File::open(records.join(id)).unwrap();
        // SAFETY: the descriptor is open for the whole call.
        assert_eq!(
            unsafe { libc::flock(running.as_raw_fd(), libc::LOCK_EX) },
            0
        );
        let error = refusal();
        assert!(error.contains("right now"), "{error}");
        assert!(!error.contains("unlock"), "{error}");
        drop(running);

        let error = refusal();
        assert!(error.contains("still has to finish"), "{error}");
        std::fs::remove_file(records.join(id)).unwrap();
        let error = refusal();
        assert!(error.contains("cut short"), "{error}");
        assert!(error.contains("worktree unlock -- "), "{error}");
        assert!(fixture.worktree.exists() && fixture.registered());
    });
}

#[test]
fn a_missing_worktree_cagents_can_still_put_back_is_not_to_be_unlocked() {
    isolated(|fixture| {
        let id = "6f1c1f0e-3a53-4d0c-9d5e-0d6c3f1b2a4a";
        let reason = format!("cagents is deleting this worktree ({id})");
        git(
            &fixture.root,
            &[
                "worktree",
                "lock",
                "--reason",
                &reason,
                ".worktrees/feature",
            ],
        );
        let records = fixture.root.join(".git/cagents/removals");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(records.join(id), "damaged").unwrap();
        std::fs::remove_dir_all(&fixture.worktree).unwrap();
        let refusal = || review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();
        let error = refusal();
        assert!(error.contains("still has to finish"), "{error}");
        assert!(error.contains(&id.replace('-', "")), "{error}");
        std::fs::remove_file(records.join(id)).unwrap();
        let error = refusal();
        assert!(error.contains("cut short"), "{error}");
        assert!(error.contains("worktree unlock -- "), "{error}");
        assert!(!error.contains(".cagents-deleted-"), "{error}");
        // Unlocked and removed, nothing would lead back to its files.
        let hidden = format!(".cagents-deleted-{}", id.replace('-', ""));
        let aside = fixture.worktree.with_file_name(hidden);
        std::fs::create_dir(&aside).unwrap();
        let error = refusal();
        let quoted = |path: &Path| crate::process::shell_quote(path.to_str().unwrap());
        let back = format!("`mv -- {} {}`", quoted(&aside), quoted(&fixture.worktree));
        let unlock = error.find("worktree unlock -- ");
        assert!(
            error.find(&back).is_some_and(|at| Some(at) < unlock),
            "{error}"
        );
        assert!(fixture.registered());
    });
}

#[test]
fn a_worktree_whose_folder_is_gone_loses_only_its_record() {
    isolated(|fixture| {
        std::fs::remove_dir_all(&fixture.worktree).unwrap();
        let review = fixture.review();
        assert!(matches!(&review.content, Content::Missing { branch, .. }
            if branch.as_deref() == Some("feature")));
        let confirmed = fixture.confirm(&review);

        // A folder that came back is a different thing to confirm.
        std::fs::create_dir(&fixture.worktree).unwrap();
        std::fs::write(fixture.worktree.join("file"), "kept\n").unwrap();
        let error = fixture.delete(&confirmed).unwrap_err();
        assert!(error.contains("no longer tracks this folder"), "{error}");
        assert!(fixture.worktree.join("file").exists() && fixture.registered());

        std::fs::remove_dir_all(&fixture.worktree).unwrap();
        assert_eq!(fixture.deleted(&confirmed).worktree, None);
        assert!(!fixture.registered());
        git(&fixture.root, &["rev-parse", "refs/heads/feature"]);
    });
}

/// Unmounting a disk doesn't change its mount point. The person may still know
/// that the worktree is gone.
#[test]
fn a_worktree_that_may_be_on_a_disconnected_disk_can_still_be_deleted() {
    isolated(|fixture| {
        std::fs::remove_dir_all(&fixture.worktree).unwrap();
        let folder = std::fs::File::open(fixture.worktree.parent().unwrap()).unwrap();
        folder.set_modified(std::time::UNIX_EPOCH).unwrap();
        let review = fixture.review();
        let Content::Disconnected { branch, token } = review.content.clone() else {
            panic!("{review:?}");
        };
        let all = Capabilities::supported();
        assert_eq!(fixture.review_offering(all), review);
        // An app from before it can't read it, and deletes what it is shown.
        let older = fixture.review_offering(all.without(Capability::WorktreeDisconnected));
        let expected = Review {
            content: Content::Missing { branch, token },
            ..review
        };
        assert_eq!(older, expected);
        let admin = fixture.root.join(".git/worktrees/feature");
        std::fs::write(admin.join("MERGE_HEAD"), "").unwrap();
        let refused =
            self::review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();
        let disk = refused.find("a disk that isn't connected").unwrap();
        assert!(disk < refused.find("To bring that worktree back").unwrap());
        std::fs::remove_file(admin.join("MERGE_HEAD")).unwrap();

        fixture.deleted(&fixture.confirm(&older));
        assert!(!fixture.registered());
    });
}

#[test]
fn a_missing_folder_on_a_branch_without_commits_can_be_reviewed() {
    isolated(|fixture| {
        git(&fixture.worktree, &["switch", "-q", "--orphan", "empty"]);
        std::fs::write(fixture.worktree.join("staged"), "only here\n").unwrap();
        git(&fixture.worktree, &["add", "staged"]);
        let kept = fixture.root.join("kept");
        std::fs::rename(&fixture.worktree, &kept).unwrap();
        let refused = review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();
        assert!(refused.contains("staged changes"), "{refused}");

        std::fs::rename(&kept, &fixture.worktree).unwrap();
        git(&fixture.worktree, &["rm", "-q", "--cached", "staged"]);
        std::fs::remove_dir_all(&fixture.worktree).unwrap();
        fixture.deleted(&fixture.confirm(&fixture.review()));
        assert!(!fixture.registered());
    });
}

/// Git keeps a worktree's index apart from its folder.
#[test]
fn staged_work_outlives_a_missing_folder() {
    isolated(|fixture| {
        let confirmed = {
            let kept = fixture.root.join("kept");
            std::fs::rename(&fixture.worktree, &kept).unwrap();
            let confirmed = fixture.confirm(&fixture.review());
            std::fs::rename(&kept, &fixture.worktree).unwrap();
            confirmed
        };
        std::fs::write(fixture.worktree.join("staged"), "only here\n").unwrap();
        git(&fixture.worktree, &["add", "staged"]);
        std::fs::remove_dir_all(&fixture.worktree).unwrap();

        let refused = review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();
        assert!(refused.contains("staged changes"), "{refused}");
        let refused = fixture.delete(&confirmed).unwrap_err();
        assert!(refused.contains("staged changes"), "{refused}");
        let quoted = |path: &Path| crate::process::shell_quote(&path.to_string_lossy());
        let remove = format!(
            "`git -C {} worktree remove -- {}`",
            quoted(&fixture.root),
            quoted(&fixture.worktree)
        );
        let (keep, discard) = refused
            .split_once("To discard staged changes and anything else only that record holds, run ")
            .unwrap();
        assert!(
            keep.contains("If the project is on another device, run the commands there."),
            "{refused}"
        );
        assert!(
            keep.contains("To bring that worktree back, run:\n"),
            "{refused}"
        );
        assert!(!keep.contains("a disk that isn't connected"), "{refused}");
        assert_eq!(discard, format!("{remove}."));
        assert!(fixture.registered());
    });
}

/// Discarding the staged changes would take these along.
#[test]
fn commits_moved_away_from_are_told_beside_staged_work() {
    isolated(|fixture| {
        git(&fixture.worktree, &["checkout", "-q", "--detach"]);
        let left = commit(&fixture, "left behind");
        git(&fixture.worktree, &["checkout", "-q", "feature"]);
        std::fs::write(fixture.worktree.join("staged"), "only here\n").unwrap();
        git(&fixture.worktree, &["add", "staged"]);
        std::fs::remove_dir_all(&fixture.worktree).unwrap();
        let refused = || review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();
        let error = refused();
        let (keep, _) = error.split_once("To discard staged changes").unwrap();
        assert!(keep.contains(&format!("git branch NAME {left}")), "{error}");

        // What can't be told isn't passed over.
        let log = fixture.root.join(".git/worktrees/feature/logs/HEAD");
        std::fs::write(log, "damaged\n").unwrap();
        let error = refused();
        assert!(error.contains("staged changes"), "{error}");
        assert!(error.contains("can't be kept"), "{error}");
    });
}

#[test]
fn changes_a_merge_set_aside_stay_and_the_way_to_the_stash_is_told() {
    isolated(|fixture| {
        let draft = fixture.worktree.join("draft");
        std::fs::write(&draft, "only here\n").unwrap();
        git(&fixture.worktree, &["add", "draft"]);
        let commit = git(&fixture.worktree, &["stash", "create"]);
        git(&fixture.worktree, &["rm", "-q", "-f", "draft"]);
        let confirmed = fixture.confirm(&fixture.review());
        let admin = git(&fixture.worktree, &["rev-parse", "--absolute-git-dir"]);
        let set_aside = Path::new(&admin).join("MERGE_AUTOSTASH");
        std::fs::write(set_aside, format!("{commit}\n")).unwrap();

        let refused = || review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();
        assert!(refused().contains("`git merge --quit`"), "{}", refused());
        let error = fixture.delete(&confirmed).unwrap_err();
        assert!(error.contains("`git merge --quit`"), "{error}");
        assert!(fixture.worktree.exists() && fixture.registered());

        std::fs::remove_dir_all(&fixture.worktree).unwrap();
        let store = format!("`git stash store {commit} ");
        assert!(refused().contains(&store), "{}", refused());
        assert!(fixture.registered());
    });
}

#[test]
fn a_ref_only_the_worktree_has_outlives_a_missing_folder() {
    isolated(|fixture| {
        git(
            &fixture.worktree,
            &["update-ref", "refs/worktree/mark", "HEAD"],
        );
        std::fs::remove_dir_all(&fixture.worktree).unwrap();
        let refused = review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();
        assert!(refused.contains("refs/worktree/mark"), "{refused}");
        assert!(refused.contains("To bring that worktree back"), "{refused}");

        // Discarding isn't left as the only thing to do once that can't be told.
        std::fs::write(fixture.root.join(".git/worktrees/feature/index"), "damaged").unwrap();
        let refused = review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();
        let (unknown, repair, discard) = (
            refused.find("couldn't be worked out"),
            refused.find("git worktree repair"),
            refused.find("To discard the ref refs/worktree/mark and anything else"),
        );
        assert!(
            unknown.is_some() && unknown < repair && repair < discard,
            "{refused}"
        );
    });
}

#[test]
fn what_no_snapshot_keeps_is_confirmed_as_it_is_now() {
    isolated(|fixture| {
        let nested = fixture.worktree.join("vendor");
        std::fs::create_dir(&nested).unwrap();
        git(&nested, &["init", "-q"]);
        std::fs::write(nested.join("draft"), "one\n").unwrap();
        std::fs::create_dir_all(fixture.root.join(".git/info")).unwrap();
        std::fs::write(fixture.root.join(".git/info/exclude"), ".env\n").unwrap();
        std::fs::write(fixture.worktree.join(".env"), "a\n").unwrap();

        let confirmed = fixture.confirm(&fixture.review());
        std::fs::write(nested.join("draft"), "longer\n").unwrap();
        fixture.changed(&confirmed);
        let confirmed = fixture.confirm(&fixture.review());
        std::fs::write(fixture.worktree.join(".env"), "secret\n").unwrap();
        fixture.changed(&confirmed);
        assert!(nested.join("draft").exists());
        // Without anything a snapshot could keep, none is taken.
        let deleted = fixture.deleted(&fixture.confirm(&fixture.review()));
        assert_eq!(deleted.snapshot, None);
    });
}

/// A snapshot doesn't hold them, so whoever deletes the worktree is told, and
/// asked again if there are more by then.
#[test]
fn files_undo_could_put_back_are_named_before_they_go() {
    isolated(|fixture| {
        let admin = git(&fixture.worktree, &["rev-parse", "--absolute-git-dir"]);
        let leave = |id| discards::leave(Path::new(&admin), &fixture.worktree, id);
        let unaware = fixture.confirm(&fixture.review());
        let store = leave("one");
        fixture.changed(&unaware);
        let named = fixture.review();
        let discarded = |review: &Review| match &review.content {
            Content::WithDiscards { discarded, .. } => discarded.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            discarded(&named),
            "It keeps 1 discarded file for Undo, which would be lost with it."
        );

        let all = Capabilities::supported();
        assert_eq!(fixture.review_offering(all), named);
        // An app from before it is told too, as well as it can show it.
        let older = fixture.review_offering(all.without(Capability::WorktreeDisconnected));
        assert!(matches!(older.content, Content::Inspected(_)));
        assert_eq!(older.token(), named.token());
        let inspection = older.inspection().unwrap();
        assert!(inspection.ignored[0].path.contains("Undo"), "{older:?}");
        assert_eq!(inspection.ignored_total, 1);

        // More, while a session is open.
        let session = spawn(&fixture.host, &fixture.worktree).id;
        let confirmed = fixture.confirm(&fixture.review());
        leave("two");
        fixture.changed(&confirmed);
        assert!(fixture.worktree.exists() && fixture.hosts(session));

        // What can't be read keeps the worktree, and its sessions.
        let confirmed = fixture.confirm(&fixture.review());
        let paths = store.join("discard-two/original-paths");
        let whole = std::fs::read(&paths).unwrap();
        std::fs::write(&paths, "cut").unwrap();
        let refused = review(&fixture.host, USER, &fixture.root, &fixture.worktree).unwrap_err();
        for error in [refused, fixture.delete(&confirmed).unwrap_err()] {
            assert!(error.contains("can't be read"), "{error}");
            assert!(error.contains("`cagents work rm --discard`"), "{error}");
        }
        assert!(fixture.worktree.exists() && fixture.hosts(session));
        std::fs::write(&paths, whole).unwrap();

        // What a snapshot can hold is saved all the same.
        std::fs::write(fixture.worktree.join("draft"), "unsaved\n").unwrap();
        let deleted = fixture.deleted(&fixture.confirm(&fixture.review()));
        assert!(deleted.snapshot.is_some());
        assert!(!fixture.worktree.exists());
    });
}

/// Nothing but the branch itself holds these commits.
#[test]
fn the_default_branch_has_not_landed_in_itself() {
    isolated(|fixture| {
        git(&fixture.root, &["switch", "-q", "--detach"]);
        git(&fixture.root, &["branch", "-f", "main"]);
        git(&fixture.worktree, &["switch", "-q", "main"]);
        git(
            &fixture.worktree,
            &["commit", "-q", "--allow-empty", "-m", "only here"],
        );
        let review = fixture.review();
        assert_eq!(review.inspection().unwrap().verdict, Verdict::CommitsKept);
        let mut confirmed = fixture.confirm(&review);
        confirmed.delete_branch = true;
        let deleted = fixture.deleted(&confirmed);
        assert_eq!(deleted.deleted_branch, None);
        git(&fixture.root, &["rev-parse", "refs/heads/main"]);
    });
}

#[test]
fn a_link_at_the_worktrees_path_is_not_followed() {
    isolated(|fixture| {
        let confirmed = fixture.confirm(&fixture.review());
        let moved = fixture.root.join("moved");
        std::fs::rename(&fixture.worktree, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &fixture.worktree).unwrap();
        fixture.delete(&confirmed).unwrap_err();
        assert!(moved.join(".git").exists());
    });
}

#[test]
fn the_branch_goes_only_once_its_work_landed() {
    isolated(|fixture| {
        git(
            &fixture.worktree,
            &["commit", "-q", "--allow-empty", "-m", "own"],
        );
        std::fs::write(fixture.worktree.join("own"), "own\n").unwrap();
        git(&fixture.worktree, &["add", "."]);
        git(&fixture.worktree, &["commit", "-q", "-m", "own file"]);
        let mut confirmed = fixture.confirm(&fixture.review());
        confirmed.delete_branch = true;
        let deleted = fixture.deleted(&confirmed);
        assert_eq!(deleted.deleted_branch, None);
        assert!(deleted.branch_error.unwrap().contains("landed"));
        git(&fixture.root, &["merge", "-q", "feature"]);

        git(
            &fixture.root,
            &["worktree", "add", "-q", ".worktrees/feature", "feature"],
        );
        let mut confirmed = fixture.confirm(&fixture.review());
        confirmed.delete_branch = true;
        let deleted = fixture.deleted(&confirmed);
        assert_eq!(deleted.branch_error, None);
        assert_eq!(deleted.deleted_branch.as_deref(), Some("feature"));
        assert_eq!(git(&fixture.root, &["branch", "--list", "feature"]), "");
    });
}

/// The stash outlives the worktree, and the project says which ignored folders
/// matter, so the review a window gets says both.
#[test]
fn a_review_says_what_is_stashed_and_which_ignored_folders_matter() {
    use crate::control::ControlClient;
    isolated(|fixture| {
        const LIST: &str = "cagents.cleanupDisposableDirectories";
        // This daemon has no Work board, which reads pull requests.
        const UNREAD: &str = "Its pull requests haven't been read.";
        std::fs::write(fixture.worktree.join("tracked"), "one\n").unwrap();
        git(&fixture.worktree, &["add", "."]);
        git(&fixture.worktree, &["commit", "-q", "-m", "tracked"]);
        let judgement = fixture.review().judgement.unwrap();
        assert_eq!(judgement.reasons(), [UNREAD]);
        assert!(judgement.disposable.unwrap().contains(&"target".to_owned()));

        std::fs::write(fixture.worktree.join("tracked"), "two\n").unwrap();
        git(&fixture.worktree, &["stash", "push", "-q"]);
        git(&fixture.root, &["config", "--local", LIST, r#"["out"]"#]);
        let (client, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let host = Arc::clone(&fixture.host);
        let server = std::thread::spawn(move || super::super::serve_fixture_user(peer, 3, host));
        let mut client = ControlClient::from_stream(client).unwrap();
        let review = client
            .review_worktree(fixture.root.clone(), fixture.worktree.clone())
            .unwrap()
            .unwrap();
        let judgement = review.judgement.clone().unwrap();
        assert_eq!(
            judgement.reasons(),
            ["It has changes stashed on its branch.", UNREAD]
        );
        assert_eq!(judgement.disposable, Some(vec!["out".to_owned()]));
        // A window from before it gets the review it knows.
        let ask = Request::Review {
            repository: fixture.root.clone(),
            path: fixture.worktree.clone(),
        };
        let older = client.worktree_deletion(ask).unwrap();
        let expected = Review {
            judgement: None,
            ..*review
        };
        assert_eq!(older, Some(Reply::Reviewed(Box::new(expected))));
        drop(client);
        server.join().unwrap();

        // A list that can't be read passes over nothing.
        git(&fixture.root, &["config", "--local", LIST, "x"]);
        assert_eq!(fixture.review().judgement.unwrap().disposable, None);
    });
}

#[test]
fn an_agent_cannot_delete_a_worktree() {
    use crate::control::{ControlClient, ControlError};
    use std::os::unix::net::UnixStream;
    isolated(|fixture| {
        const CONTROL: u64 = 3;
        const AGENT_CONTROL: u64 = 4;
        let connect = |id: u64| {
            let (client, peer) = UnixStream::pair().unwrap();
            let host = Arc::clone(&fixture.host);
            let server =
                std::thread::spawn(move || super::super::serve_fixture_user(peer, id, host));
            (ControlClient::from_stream(client).unwrap(), server)
        };
        let (mut client, server) = connect(CONTROL);
        let ask = Request::Review {
            repository: fixture.root.clone(),
            path: fixture.worktree.clone(),
        };
        let Some(Reply::Reviewed(review)) = client.worktree_deletion(ask).unwrap() else {
            panic!("expected a review");
        };
        let request = Request::Delete(Box::new(fixture.confirm(&review)));

        let (mut agent, agent_server) = connect(AGENT_CONTROL);
        fixture
            .host
            .client_standing()
            .lock()
            .agent_clients
            .insert(AGENT_CONTROL, Lineage(TerminalId::new()));
        let denied = agent.worktree_deletion(request.clone()).unwrap_err();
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
        drop(agent);
        agent_server.join().unwrap();
        assert!(fixture.worktree.exists());

        let reply = client.worktree_deletion(request).unwrap();
        assert!(matches!(reply, Some(Reply::Deleted(_))), "{reply:?}");
        assert!(!fixture.worktree.exists());
        drop(client);
        server.join().unwrap();
    });
}
