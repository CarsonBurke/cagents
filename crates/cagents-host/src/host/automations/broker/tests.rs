use super::*;
use crate::host::state::HostState;

fn manual_precheck_fixture() -> (
    tempfile::TempDir,
    SharedHost,
    Handle,
    crate::automations::Automation,
) {
    use crate::{host::model::Registry, model::ProjectKind, workspace_model::ModelEdit};

    let directory = tempfile::tempdir().unwrap();
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: "/fixture".into(),
            name: "Fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let definition = serde_json::from_value(serde_json::json!({
            "name":"Manual check", "prompt":"Fixture prompt",
            "agent":{"provider":"Claude","account":null,"target":{"repository":"/fixture","directory":"/fixture","channel":null},"surface":"Chat","model":null,"permission_mode":null},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":{"command":"exit 0","timeout_seconds":1}
        })).unwrap();
    let automation = registry
        .create_automation(
            definition,
            100,
            crate::automations::DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    let host = crate::host::service::test_host();
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(&host),
        registry: Arc::new(Mutex::new(registry)),
        root: directory.path().join("prechecks"),
        wake: Wake::default(),
        workers: Mutex::default(),
        launching: Mutex::default(),
        cleanup: Mutex::new(None),
        attention: Mutex::default(),
        notifications: Mutex::default(),
        sign_in_notices: Mutex::default(),
        slots: Mutex::default(),
        unsent: Mutex::default(),
        unretired: Mutex::default(),
        command_triggers: Default::default(),
        trigger_file: Default::default(),
        command_in_flight: Default::default(),
    }));
    (directory, host, handle, automation)
}

#[test]
fn staging_census_waits_for_publication_to_release_workers() {
    use std::os::unix::fs::OpenOptionsExt;

    let (_directory, _host, handle, _) = manual_precheck_fixture();
    let root = &handle.0.root;
    crate::secure_file::prepare_private_directory(root).unwrap();
    let firing = Uuid::new_v4();
    let stage = root.join(format!(".{firing}.retired-{}", Uuid::new_v4()));
    let receipt = root.join(format!("{firing}.retired"));
    let publisher = handle.0.workers.lock().unwrap();
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&stage)
        .unwrap();
    *handle.0.cleanup.lock().unwrap() = Some(open_precheck_census(root).unwrap());

    std::thread::scope(|scope| {
        let (finished, done) = std::sync::mpsc::channel();
        let handle = &handle;
        let sweep = scope.spawn(move || {
            assert!(!handle.sweep_prechecks().unwrap());
            finished.send(()).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.0.cleanup.lock().unwrap().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let enumerated = handle.0.cleanup.lock().unwrap().is_none();
        let waited = done.recv_timeout(Duration::from_millis(100))
            == Err(std::sync::mpsc::RecvTimeoutError::Timeout);
        let published = std::fs::rename(&stage, &receipt);
        drop(publisher);
        sweep.join().unwrap();
        assert!(enumerated, "the census never reached the staging entry");
        assert!(
            waited,
            "the census completed while the publisher held the lock"
        );
        published.unwrap();
    });
    assert!(receipt.is_file());
}

/// The scheduler can look at a merge's run while the thread that heard of the
/// merge is still starting its first command.
#[test]
fn a_tick_leaves_a_merges_first_command_to_the_thread_starting_it() {
    let (_directory, host, handle, automation) = manual_precheck_fixture();
    let mut definition = automation.definition.clone();
    definition.when = crate::automations::When::PullRequestMerged {
        scope: crate::automations::PromptScope::Project,
    };
    let automation = {
        let mut registry = handle.0.registry.lock().unwrap();
        let created = registry
            .create_automation(definition, 100, automation.target_identity)
            .unwrap();
        registry
            .set_event_automation_enabled(created.id, created.revision, true, true, 100)
            .unwrap()
    };
    let merge = crate::automations::merges::Merge {
        project: "/fixture".into(),
        repository: "owner/code".into(),
        number: 42,
        title: "Fixture".into(),
        url: "https://github.com/owner/code/pull/42".into(),
        merged_at: "2026-12-01T10:00:00Z".into(),
        merged_ms: 1,
        worktree: "/fixture".into(),
        branch: "fixture".into(),
        uncommitted: Some(false),
    };
    let (claim, launching) = handle
        .claim_on_event(
            automation.id,
            automation.execution_revision,
            merge.trigger(Uuid::new_v4()).into(),
            &merge.input(),
            None,
            &AccountRoute::Saved,
        )
        .unwrap();
    assert_eq!(claim.firing.state, FiringState::Prechecking);
    assert!(handle.observe_precheck(&host, &claim.firing, 300).unwrap());
    assert!(!handle.0.root.join(claim.firing.id.to_string()).exists());
    assert!(handle.0.workers.lock().unwrap().is_empty());

    drop(launching);
    assert!(handle.0.launching.lock().unwrap().is_empty());
}

/// An accepted off-schedule prompt-answering firing is left alone while its
/// thread is still launching it, and failed immediately instead of retried
/// once left unsent by an earlier daemon.
#[test]
fn an_unsent_prompt_answering_firing_is_skipped_while_launching_and_failed_once_orphaned() {
    let (_directory, host, handle, automation) = manual_precheck_fixture();
    let mut definition = automation.definition.clone();
    definition.when = crate::automations::When::PermissionPrompt {
        scope: crate::automations::PromptScope::Everywhere,
    };
    definition.agent.provider = crate::agent::Provider::Codex;
    definition.agent.permission_mode = Some("never/read-only".into());
    definition.precheck = None;
    let automation = {
        let mut registry = handle.0.registry.lock().unwrap();
        let created = registry
            .create_automation(definition, 100, automation.target_identity)
            .unwrap();
        registry
            .set_event_automation_enabled(created.id, created.revision, true, true, 100)
            .unwrap()
    };
    let (claim, launching) = handle
        .claim_on_event(
            automation.id,
            automation.execution_revision,
            Trigger::PermissionPrompts {
                request: Uuid::new_v4(),
                prompts: 1,
            }
            .into(),
            "Review pending prompt",
            None,
            &AccountRoute::Saved,
        )
        .unwrap();
    assert_eq!(claim.firing.state, FiringState::Accepted);
    assert!(launching.is_some());
    let run = claim.firing.run.expect("the firing accepted a run");
    {
        let registry = handle.0.registry.lock().unwrap();
        let unsent = registry
            .unsent_automation_run(&claim.firing)
            .unwrap()
            .expect("the run is unsent before launch");
        assert!(unsent.answers_prompts);
    }

    // While the claiming thread still owns the launch, retry_unsent leaves it
    // alone and schedules no retry.
    let run_state = |registry: &Registry| registry.agent_run(run).unwrap().state;
    assert_eq!(handle.retry_unsent(&host, 300).unwrap(), None);
    {
        let registry = handle.0.registry.lock().unwrap();
        assert_eq!(
            registry.automation_firing(claim.firing.id).unwrap().state,
            FiringState::Accepted
        );
        assert_eq!(
            run_state(&registry),
            crate::agent_execution::State::Accepted
        );
    }

    // Once no in-flight launch owns it, retry_unsent settles it immediately
    // without scheduling a retry or pausing the automation.
    drop(launching);
    assert!(handle.0.launching.lock().unwrap().is_empty());
    assert_eq!(handle.retry_unsent(&host, 310).unwrap(), None);
    assert!(handle.0.unsent.lock().unwrap().is_empty());
    let registry = handle.0.registry.lock().unwrap();
    let firing = registry.automation_firing(claim.firing.id).unwrap();
    assert_eq!(firing.state, FiringState::Failed);
    assert!(firing.diagnostic.is_some());
    assert_eq!(run_state(&registry), crate::agent_execution::State::Failed);
    let saved = registry.automation(automation.id).unwrap();
    assert!(saved.enabled);
    assert_eq!(saved.active_firing, None);
}

/// Has the owner of `firing` in `directory` record that it started in `boot`.
fn save_started(directory: &std::path::Path, firing: &Firing, boot: crate::model::BootId) {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(directory.join("started"))
        .unwrap();
    let started = serde_json::json!({
        "firing": firing.id,
        "revision": firing.revision,
        "boot": boot,
        "pid": 1,
        "start": 1,
    });
    serde_json::to_writer(file, &started).unwrap();
}

/// Seeds an unlocked real owner lease and current-boot start record without a
/// receipt, as when a spawned supervisor ended before finishing cleanup.
fn save_unconfirmed_owner(root: &std::path::Path, firing: &Firing) {
    use std::os::unix::fs::OpenOptionsExt;

    crate::secure_file::prepare_private_directory(root).unwrap();
    let directory = root.join(firing.id.to_string());
    crate::secure_file::prepare_private_directory(&directory).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory.join("lease"))
        .unwrap();
    save_started(&directory, firing, crate::daemon::read_boot_id().unwrap());
}

fn overdue_daily_schedule(
    definition: &mut crate::automations::Definition,
    now: u64,
) -> crate::automations::Occurrence {
    let minute = (now / 60_000 + 12 * 60) % (24 * 60);
    definition.when.schedule_mut().unwrap().pattern = crate::automations::SchedulePattern::Daily {
        hour: (minute / 60).try_into().unwrap(),
        minute: (minute % 60).try_into().unwrap(),
    };
    let previous = Compiled::new(definition.when.schedule().unwrap())
        .unwrap()
        .next_after(now - 24 * 60 * 60 * 1000)
        .unwrap();
    assert!(previous.due_ms < now);
    previous
}

#[test]
fn manual_precheck_claim_defers_only_its_own_recovery_until_worker_publication() {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

    let (_directory, host, handle, automation) = manual_precheck_fixture();
    let request = Uuid::new_v4();
    let (claim, launching) = handle
        .claim_manual(
            automation.id,
            1,
            request,
            None,
            true,
            None,
            None,
            None,
            &AccountRoute::Saved,
            200,
        )
        .unwrap();
    assert!(launching.is_some());
    // A concurrent retry reads the same durable receipt but must not take
    // away the original launch's custody when its own scope ends.
    let (retried, retry_launching) = handle
        .claim_manual(
            automation.id,
            1,
            request,
            None,
            true,
            None,
            None,
            None,
            &AccountRoute::Saved,
            201,
        )
        .unwrap();
    assert!(!retried.created);
    assert_eq!(retried.firing.id, claim.firing.id);
    assert!(retry_launching.is_none());
    drop(retry_launching);

    // This other committed firing has no in-process launch custodian,
    // and its spawned owner ended without a receipt, exactly as after restart.
    let recovered = {
        let mut registry = handle.0.registry.lock().unwrap();
        let other = registry
            .create_automation(
                automation.definition.clone(),
                100,
                automation.target_identity,
            )
            .unwrap();
        registry
            .claim_automation(
                other.id,
                1,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap()
            .firing
    };
    save_unconfirmed_owner(&handle.0.root, &recovered);
    let observer = handle.clone();
    let observed_host = host.clone();
    let pending_id = claim.firing.id;
    let recovered_id = recovered.id;
    std::thread::spawn(move || {
        // Obtain the actual committed active census, as tick does; do not
        // inject a fabricated firing into the observation under test.
        let active = observer
            .0
            .registry
            .lock()
            .unwrap()
            .active_automation_firings()
            .unwrap();
        assert_eq!(active.len(), 2);
        for firing in active {
            assert_eq!(
                observer
                    .observe_precheck(&observed_host, &firing, 300)
                    .unwrap(),
                firing.id == pending_id
            );
        }
    })
    .join()
    .unwrap();
    {
        let registry = handle.0.registry.lock().unwrap();
        assert_eq!(
            registry.automation_firing(pending_id).unwrap().state,
            FiringState::Prechecking
        );
        assert_eq!(
            registry.automation_firing(recovered_id).unwrap().state,
            FiringState::Interrupted
        );
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .blocked
                .is_none()
        );
    }
    assert!(!handle.0.workers.lock().unwrap().contains_key(&pending_id));

    // Publish a real lease-backed owner record, without launching a shell
    // or provider. Publication precedes releasing the launch guard, just
    // as Worker::launch followed by workers.insert does in production.
    crate::secure_file::prepare_private_directory(&handle.0.root).unwrap();
    let owner_directory = handle.0.root.join(pending_id.to_string());
    crate::secure_file::prepare_private_directory(&owner_directory).unwrap();
    let lease = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(owner_directory.join("lease"))
        .unwrap();
    assert_eq!(
        unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    handle.0.workers.lock().unwrap().insert(
        pending_id,
        Worker::recover(&handle.0.root, pending_id, claim.firing.revision),
    );
    drop(launching);
    assert!(handle.observe_precheck(&host, &claim.firing, 400).unwrap());
    assert_eq!(
        handle
            .0
            .registry
            .lock()
            .unwrap()
            .automation_firing(pending_id)
            .unwrap()
            .state,
        FiringState::Prechecking
    );
    // Once ownership really disappears without a receipt, normal recovery
    // must still record uncertainty rather than inventing success.
    save_started(
        &owner_directory,
        &claim.firing,
        crate::daemon::read_boot_id().unwrap(),
    );
    drop(lease);
    assert!(!handle.observe_precheck(&host, &claim.firing, 500).unwrap());
    assert_eq!(
        handle
            .0
            .registry
            .lock()
            .unwrap()
            .automation_firing(pending_id)
            .unwrap()
            .state,
        FiringState::Interrupted
    );
}

#[test]
fn a_definition_that_can_no_longer_start_pauses_before_its_precheck() {
    let (_directory, host, handle, automation) = manual_precheck_fixture();
    let enabled = handle
        .0
        .registry
        .lock()
        .unwrap()
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(crate::automations::Occurrence {
                due_ms: 60_000,
                local: "1970-01-01T00:01".into(),
            }),
            true,
            100,
        )
        .unwrap();
    let (mut claim, launching) = handle
        .claim_manual(
            automation.id,
            enabled.execution_revision,
            Uuid::new_v4(),
            None,
            true,
            None,
            None,
            None,
            &AccountRoute::Saved,
            200,
        )
        .unwrap();
    assert_eq!(claim.firing.state, FiringState::Prechecking);
    // As read back from a definition saved before each provider's
    // permission modes were checked; the fixture's target never exists,
    // so this is refused first or not at all.
    claim.definition.agent.permission_mode = Some("never".into());
    let firing = claim.firing.id;
    handle.launch(&host, claim).unwrap();
    drop(launching);
    let registry = handle.0.registry.lock().unwrap();
    let firing = registry.automation_firing(firing).unwrap();
    assert_eq!(firing.state, FiringState::Failed);
    assert!(
        firing
            .diagnostic
            .as_deref()
            .unwrap()
            .starts_with("Claude Code has no permission mode \"never\"")
    );
    assert!(!handle.0.workers.lock().unwrap().contains_key(&firing.id));
    let automation = registry.automation(automation.id).unwrap();
    assert!(!automation.enabled);
    assert!(automation.next.is_none());
}

/// As when a system update takes a time zone away: that automation is paused
/// and says why, and one due after it still has its turn.
#[test]
fn a_schedule_that_no_longer_resolves_pauses_only_its_own_automation() {
    // A tick claims nothing while an update holds the runtime folder's fence,
    // which other test programs share.
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::a_schedule_that_no_longer_resolves_pauses_only_its_own_automation",
    )
    .is_some()
    {
        return;
    }
    let (_directory, host, handle, broken) = manual_precheck_fixture();
    let now = service::now().unwrap();
    let registry = || handle.0.registry.lock().unwrap();
    let mut definition = broken.definition.clone();
    let due = overdue_daily_schedule(&mut definition, now);
    let working = registry()
        .create_automation(
            definition.clone(),
            now,
            crate::automations::DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    definition.when.schedule_mut().unwrap().timezone = "Gone/Nowhere".into();
    let broken = registry()
        .create_automation(
            definition,
            now,
            crate::automations::DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    for (automation, due_ms) in [(&broken, due.due_ms - 60_000), (&working, due.due_ms)] {
        let due = crate::automations::Occurrence {
            due_ms,
            local: due.local.clone(),
        };
        registry()
            .set_automation_enabled(automation.id, automation.revision, Some(due), true, now)
            .unwrap();
    }

    handle.tick(&host).unwrap();

    let paused = registry().automation(broken.id).unwrap();
    assert!(!paused.enabled && paused.next.is_none());
    let run = |id| {
        let page = registry().automation_history(Some(id), None, 1).unwrap();
        page.firings.into_iter().next().expect("a run")
    };
    let refused = run(broken.id);
    assert_eq!(refused.state, FiringState::Failed);
    assert!(refused.diagnostic.unwrap().contains("Gone/Nowhere"));
    assert!(
        !registry()
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty()
    );
    let next = registry().automation(working.id).unwrap();
    assert!(
        next.next.is_none_or(|next| next.due_ms > now),
        "it had its turn"
    );
    run(working.id);
}

/// Only where runs are shown is recovered: a directory put in place of the
/// approved one still waits for the person's review.
#[test]
fn a_replaced_directory_pauses_an_automation_whose_channel_is_gone() {
    use crate::{
        automations::StartProblem, model::ChannelId, model::ProjectKind, workspace_model::ModelEdit,
    };

    let (directory, host, handle, automation) = manual_precheck_fixture();
    let target = directory.path().canonicalize().unwrap().join("target");
    std::fs::create_dir(&target).unwrap();
    let identity =
        crate::host::automations::target::Identity::capture(&std::fs::File::open(&target).unwrap())
            .unwrap();
    let channel = ChannelId::new();
    let mut definition = automation.definition;
    definition.precheck = None;
    definition.agent.target = crate::agent_execution::Target {
        repository: target.clone(),
        directory: target.clone(),
        placement: Some(crate::agent_execution::Placement::Channel(channel)),
    };
    let claim = {
        let mut registry = handle.0.registry.lock().unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: target.clone(),
                name: "Target".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: target.clone(),
                title: "Chosen".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let automation = registry
            .create_automation(definition, 100, identity)
            .unwrap();
        let automation = registry
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(crate::automations::Occurrence {
                    due_ms: 60_000,
                    local: "1970-01-01T00:01".into(),
                }),
                true,
                110,
            )
            .unwrap();
        assert!(automation.enabled);
        registry
            .apply(&ModelEdit::DeleteChannel { id: channel })
            .unwrap();
        std::fs::rename(&target, directory.path().join("approved")).unwrap();
        std::fs::create_dir(&target).unwrap();
        registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap()
    };
    let firing = claim.firing.id;
    let run = claim.accepted.as_ref().unwrap().run.id;
    handle.launch(&host, claim).unwrap();
    let registry = handle.0.registry.lock().unwrap();
    let firing = registry.automation_firing(firing).unwrap();
    assert_eq!(firing.state, FiringState::Failed);
    assert_eq!(
        firing.diagnostic.as_deref(),
        Some(StartProblem::FolderDifferent.why_paused())
    );
    assert_eq!(firing.stopped_by, Some(StartProblem::FolderDifferent));
    assert_eq!(
        registry.agent_run(run).unwrap().state,
        crate::agent_execution::State::Failed
    );
    assert!(!registry.automation(firing.automation).unwrap().enabled);
}

/// Run now is refused before there is a run, and a run that was due fails, in
/// the words the automation's page has for a folder that is gone.
#[test]
fn a_deleted_folder_starts_nothing_and_is_told_the_same_by_hand_and_on_time() {
    use crate::{automations::StartProblem, model::ProjectKind, workspace_model::ModelEdit};

    let name = "host::automations::broker::tests::a_deleted_folder_starts_nothing_and_is_told_the_same_by_hand_and_on_time";
    if crate::host::agent_execution::tests::isolated(name).is_some() {
        return;
    }
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let project = directory.path().canonicalize().unwrap().join("project");
    let worktree = project.join("worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    let identity = crate::host::automations::target::Identity::capture(
        &std::fs::File::open(&worktree).unwrap(),
    )
    .unwrap();
    let mut definition = automation.definition;
    definition.agent.target = crate::agent_execution::Target {
        repository: project.clone(),
        directory: worktree.clone(),
        placement: None,
    };
    let registry = || handle.0.registry.lock().unwrap();
    let due = crate::automations::Occurrence {
        due_ms: 60_000,
        local: "1970-01-01T00:01".into(),
    };
    let automation = {
        let mut registry = registry();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: project,
                name: "Project".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let automation = registry
            .create_automation(definition, 100, identity)
            .unwrap();
        registry
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(due.clone()),
                true,
                110,
            )
            .unwrap();
        registry.automation(automation.id).unwrap()
    };
    let run_now = || {
        let request = Uuid::new_v4();
        let refusal = handle
            .run_now(
                automation.id,
                automation.execution_revision,
                request,
                true,
                None,
                None,
            )
            .unwrap_err()
            .to_string();
        let registry = registry();
        assert!(registry.active_automation_firings().unwrap().is_empty());
        assert!(
            registry
                .previous_manual_automation_firing(
                    automation.id,
                    automation.execution_revision,
                    request
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(registry.automation(automation.id).unwrap(), automation);
        refusal
    };

    std::fs::remove_dir(&worktree).unwrap();
    let gone = StartProblem::Folder.why_paused();
    assert_eq!(run_now(), gone);

    // Something that isn't a folder is there: nothing says it was deleted.
    std::fs::write(&worktree, "").unwrap();
    let refusal = run_now();
    assert_ne!(refusal, gone);
    assert!(refusal.contains("is not a folder"), "{refusal}");
    std::fs::remove_file(&worktree).unwrap();

    let claim = registry()
        .claim_automation(
            automation.id,
            automation.execution_revision,
            Some(&due),
            Trigger::Scheduled {
                occurrence: due.clone(),
            },
            Some(crate::automations::Occurrence {
                due_ms: 86_460_000,
                local: "1970-01-02T00:01".into(),
            }),
            false,
            None,
            60_000,
        )
        .unwrap();
    let firing = claim.firing.id;
    handle.launch(&host, claim).unwrap();
    let registry = registry();
    let firing = registry.automation_firing(firing).unwrap();
    assert_eq!(firing.state, FiringState::Failed);
    assert_eq!(firing.diagnostic.as_deref(), Some(gone));
    assert_eq!(firing.stopped_by, Some(StartProblem::Folder));
    assert!(!registry.automation(automation.id).unwrap().enabled);
}

#[test]
fn an_unremovable_retired_precheck_receipt_does_not_block_due_work() {
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_unremovable_retired_precheck_receipt_does_not_block_due_work",
    )
    .is_some()
    {
        return;
    }
    retired_precheck_receipt_does_not_block_due_work(true);
}

#[test]
fn an_unverifiable_retired_precheck_receipt_does_not_block_due_work() {
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_unverifiable_retired_precheck_receipt_does_not_block_due_work",
    )
    .is_some()
    {
        return;
    }
    retired_precheck_receipt_does_not_block_due_work(false);
}

fn retired_precheck_receipt_does_not_block_due_work(block_unlink: bool) {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let (_directory, host, handle, automation) = manual_precheck_fixture();
    let now = service::now().unwrap();
    let mut definition = automation.definition;
    let previous = overdue_daily_schedule(&mut definition, now);
    {
        let mut registry = handle.0.registry.lock().unwrap();
        let (_, identity) = registry.automation_for_start(automation.id).unwrap();
        let automation = registry
            .edit_automation(
                automation.id,
                automation.revision,
                definition,
                now,
                identity,
            )
            .unwrap();
        registry
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(previous.clone()),
                true,
                now,
            )
            .unwrap();
    }

    // The firing row has already been pruned after its durable cleanup
    // ACK. Its exact on-disk retirement receipt is all that remains.
    let root = &handle.0.root;
    std::fs::DirBuilder::new().mode(0o700).create(root).unwrap();
    let firing = Uuid::new_v4();
    let receipt = root.join(format!("{firing}.retired"));
    let bytes = serde_json::to_vec(&serde_json::json!({
        "version": 1, "firing": firing, "revision": 1, "device": 2, "inode": 3
    }))
    .unwrap();
    std::fs::write(&receipt, &bytes).unwrap();
    if block_unlink {
        std::fs::set_permissions(&receipt, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o500)).unwrap();
    } else {
        // The receipt is present, but opening it as a private proof must fail.
        std::fs::set_permissions(&receipt, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    handle
        .0
        .workers
        .lock()
        .unwrap()
        .insert(firing, Worker::recover(root, firing, 1));
    let tick = handle.tick(&host);
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&receipt, std::fs::Permissions::from_mode(0o600)).unwrap();
    tick.expect("receipt collection must not block other automations");
    assert_eq!(std::fs::read(&receipt).unwrap(), bytes);
    let next = handle
        .0
        .registry
        .lock()
        .unwrap()
        .automation(automation.id)
        .unwrap()
        .next
        .unwrap();
    assert!(next.due_ms > now, "overdue schedule did not advance");
    handle.tick(&host).unwrap();
    assert!(
        !receipt.exists(),
        "the next tick should reclaim the receipt"
    );
}

#[test]
fn a_failed_precheck_retirement_ack_does_not_block_due_work() {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    if agent_execution::tests::isolated(
        "host::automations::broker::tests::a_failed_precheck_retirement_ack_does_not_block_due_work",
    )
    .is_some()
    {
        return;
    }
    for startup in [false, true] {
        let (_directory, host, handle, original) = manual_precheck_fixture();
        let now = service::now().unwrap();
        let (firing, due) = {
            let mut registry = handle.0.registry.lock().unwrap();
            let firing = registry
                .claim_automation(
                    original.id,
                    original.execution_revision,
                    None,
                    Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    now,
                )
                .unwrap()
                .firing;
            registry
                .finish_automation_precheck(
                    firing.id,
                    super::super::precheck::Outcome::Stopped {
                        state: FiringState::Skipped,
                        skip: Some(crate::automations::SkipReason::PrecheckExit),
                        diagnostic: "fixture precheck completed".into(),
                    },
                    now,
                )
                .unwrap();
            let mut definition = original.definition;
            let previous = overdue_daily_schedule(&mut definition, now);
            let due = registry
                .create_automation(definition, now, original.target_identity)
                .unwrap();
            registry
                .set_automation_enabled(due.id, due.revision, Some(previous), true, now)
                .unwrap();
            registry
                .set_automation_history_ack_failure_for_test(true)
                .unwrap();
            (firing, due.id)
        };

        let root = &handle.0.root;
        std::fs::DirBuilder::new().mode(0o700).create(root).unwrap();
        let receipt = root.join(format!("{}.retired", firing.id));
        serde_json::to_writer(
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&receipt)
                .unwrap(),
            &serde_json::json!({
                "version": 1,
                "firing": firing.id,
                "revision": firing.revision,
                "device": 2,
                "inode": 3,
            }),
        )
        .unwrap();
        if startup {
            *handle.0.cleanup.lock().unwrap() = Some(open_precheck_census(root).unwrap());
        } else {
            handle
                .0
                .workers
                .lock()
                .unwrap()
                .insert(firing.id, Worker::recover(root, firing.id, firing.revision));
        }

        handle
            .tick(&host)
            .expect("retirement ACK must not gate scheduling");
        assert!(receipt.exists(), "failed ACK must retain exact custody");
        {
            let registry = handle.0.registry.lock().unwrap();
            let next = registry.automation(due).unwrap().next.unwrap();
            assert!(
                next.due_ms > now,
                "unrelated overdue schedule did not advance"
            );
            registry
                .set_automation_history_ack_failure_for_test(false)
                .unwrap();
        }
        handle.tick(&host).unwrap();
        assert!(!receipt.exists(), "a successful ACK allows retirement");
    }
}

#[test]
fn failed_or_panicked_manual_launch_does_not_hide_missing_cleanup_forever() {
    for panic in [false, true] {
        let (_directory, host, handle, automation) = manual_precheck_fixture();
        let attempted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (claim, _launching) = handle
                .claim_manual(
                    automation.id,
                    1,
                    Uuid::new_v4(),
                    None,
                    true,
                    None,
                    None,
                    None,
                    &AccountRoute::Saved,
                    200,
                )
                .unwrap();
            // Owner spawned and recorded start before launch panicked/failed
            // ahead of in-memory worker publication.
            save_unconfirmed_owner(&handle.0.root, &claim.firing);
            if panic {
                panic!("launch interrupted before owner publication");
            }
            Err::<(), _>("launch failed before owner publication")
        }));
        if panic {
            assert!(attempted.is_err());
        } else {
            assert!(attempted.unwrap().is_err());
        }
        let active = handle
            .0
            .registry
            .lock()
            .unwrap()
            .active_automation_firings()
            .unwrap();
        assert_eq!(active.len(), 1);
        assert!(!handle.observe_precheck(&host, &active[0], 300).unwrap());
        let registry = handle.0.registry.lock().unwrap();
        let interrupted = registry.automation_firing(active[0].id).unwrap();
        assert_eq!(interrupted.state, FiringState::Interrupted);
        assert_eq!(
            registry.automation(automation.id).unwrap().active_firing,
            Some(interrupted.id)
        );
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .blocked
                .is_some()
        );
        assert!(interrupted.run.is_none());
        assert_eq!(registry.automation_update_blockers().unwrap().len(), 1);
        drop(registry);

        // Looked at again soon after, it stays. A restart of the computer
        // clears it at once.
        assert!(!handle.observe_precheck(&host, &interrupted, 400).unwrap());
        let blocked = |handle: &Handle| {
            let registry = handle.0.registry.lock().unwrap();
            let automation = registry.automation(automation.id).unwrap();
            assert_eq!(
                automation.blocked.is_some(),
                automation.active_firing.is_some()
            );
            automation.blocked.is_some()
        };
        assert!(blocked(&handle));
        let directory = handle.0.root.join(interrupted.id.to_string());
        save_started(
            &directory,
            &interrupted,
            crate::model::BootId::new("previous"),
        );
        handle.0.workers.lock().unwrap().clear();
        assert!(!handle.observe_precheck(&host, &interrupted, 500).unwrap());
        assert!(!blocked(&handle));
        let registry = handle.0.registry.lock().unwrap();
        assert_eq!(
            registry.automation_update_blockers().unwrap(),
            Vec::<String>::new()
        );
        let settled = registry.automation_firing(interrupted.id).unwrap();
        assert_eq!(settled.state, FiringState::Interrupted);
        assert!(settled.run.is_none());
    }
}

/// What became of it stays unknown, but no command may take longer than this,
/// so it then holds neither its automation nor an update, and isn't repeated.
/// A person who turned the automation on meanwhile finds it on.
#[test]
fn a_first_command_lost_sight_of_is_given_up_on() {
    for turned_on in [false, true] {
        let (_directory, host, handle, automation) = manual_precheck_fixture();
        let (claim, launching) = handle
            .claim_manual(
                automation.id,
                1,
                Uuid::new_v4(),
                None,
                true,
                None,
                None,
                None,
                &AccountRoute::Saved,
                200,
            )
            .unwrap();
        save_unconfirmed_owner(&handle.0.root, &claim.firing);
        drop(launching);
        let look = |now| {
            let firing = {
                let registry = handle.0.registry.lock().unwrap();
                registry.automation_firing(claim.firing.id).unwrap()
            };
            assert!(!handle.observe_precheck(&host, &firing, now).unwrap());
            let registry = handle.0.registry.lock().unwrap();
            registry.automation(automation.id).unwrap()
        };
        let stopped = look(300);
        assert!(!stopped.enabled && stopped.blocked.is_some());
        if turned_on {
            let next = crate::automations::Occurrence {
                due_ms: u64::MAX / 2,
                local: "2099-01-01T00:00".into(),
            };
            let mut registry = handle.0.registry.lock().unwrap();
            registry
                .set_automation_enabled(automation.id, stopped.revision, Some(next), true, 350)
                .unwrap();
        }
        let held = look(300 + FIRST_COMMAND_MS);
        assert_eq!(held.active_firing, Some(claim.firing.id));
        assert_eq!(held.enabled, turned_on);
        // It can go on for longer with nobody left to end it.
        #[cfg(target_os = "linux")]
        {
            let mut lost = std::process::Command::new("sleep")
                .arg("600")
                .env("CAGENTS_FIRST_COMMAND_OF", claim.firing.id.to_string())
                .spawn()
                .unwrap();
            let held = look(301 + FIRST_COMMAND_MS);
            lost.kill().unwrap();
            lost.wait().unwrap();
            assert_eq!(held.active_firing, Some(claim.firing.id));
        }
        let free = look(301 + FIRST_COMMAND_MS);
        assert_eq!((free.active_firing, free.blocked), (None, None));
        assert_eq!(free.enabled, turned_on);
        let registry = handle.0.registry.lock().unwrap();
        assert!(registry.automation_update_blockers().unwrap().is_empty());
        let firing = registry.automation_firing(claim.firing.id).unwrap();
        assert_eq!((firing.state, firing.run), (FiringState::Interrupted, None));
    }
}

/// As when its helper could not begin: the automation carries on, and nothing
/// stays in the way of an update.
#[test]
fn a_first_command_that_never_started_fails_without_blocking_its_automation() {
    use std::os::unix::fs::OpenOptionsExt;

    // An older daemon may have blocked the automation over it already.
    for blocked in [false, true] {
        let (_directory, host, handle, automation) = manual_precheck_fixture();
        let (claim, launching) = handle
            .claim_manual(
                automation.id,
                1,
                Uuid::new_v4(),
                None,
                true,
                None,
                None,
                None,
                &AccountRoute::Saved,
                200,
            )
            .unwrap();
        drop(launching);
        let directory = handle.0.root.join(claim.firing.id.to_string());
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join("lease"))
            .unwrap();
        let firing = {
            let mut registry = handle.0.registry.lock().unwrap();
            if blocked {
                registry
                    .interrupt_automation_precheck(claim.firing.id, "uncertain".into(), 250)
                    .unwrap();
            }
            registry.automation_firing(claim.firing.id).unwrap()
        };
        assert!(!handle.observe_precheck(&host, &firing, 300).unwrap());
        let registry = handle.0.registry.lock().unwrap();
        let saved = registry.automation(automation.id).unwrap();
        assert_eq!((saved.active_firing, saved.blocked), (None, None));
        assert_eq!(
            registry.automation_update_blockers().unwrap(),
            Vec::<String>::new()
        );
        let settled = registry.automation_firing(firing.id).unwrap();
        assert!(settled.run.is_none());
        if !blocked {
            assert_eq!(settled.state, FiringState::Failed);
            assert_eq!(
                settled.diagnostic.as_deref(),
                Some("The first command could not be started")
            );
        }
    }
}

#[test]
fn proposal_inspection_does_not_wake_scheduler_but_a_new_decline_does() {
    use crate::{
        agent::Provider,
        agent_execution::{Authority, Lineage, Origin, Spec, Surface, Target},
        automations::{
            Definition, DirectoryIdentity, ProposalState, ProposalSummary, Request, Response,
            Schedule, SchedulePattern,
        },
        host::model::Registry,
        model::{ProjectKind, TerminalId},
        workspace_model::ModelEdit,
    };
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().to_path_buf();
    let foreign_repository = directory.path().join("other-project");
    let mut model = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    for path in [&repository, &foreign_repository] {
        model
            .apply(&ModelEdit::OpenProject {
                repository: path.clone(),
                name: "Read wake fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
    }
    let host = crate::host::service::test_host();
    host.lock().unwrap().install_model(model);
    let registry = agent_execution::registry(&host).unwrap();
    // No coordinator thread, worker, provider, or timer is started. Inspect
    // the actual wake generation the scheduler's Condvar observes.
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(&host),
        registry: registry.clone(),
        root: directory.path().into(),
        wake: Wake::default(),
        workers: Mutex::default(),
        launching: Mutex::default(),
        cleanup: Mutex::new(None),
        attention: Mutex::default(),
        notifications: Mutex::default(),
        sign_in_notices: Mutex::default(),
        slots: Mutex::default(),
        unsent: Mutex::default(),
        unretired: Mutex::default(),
        command_triggers: Default::default(),
        trigger_file: Default::default(),
        command_in_flight: Default::default(),
    }));
    host.services().set_automations(Some(handle.clone()));
    let control = host.lock().unwrap().control_gate.clone();
    let _admission = control.shared();
    let without_wake = |request: Request| {
        let before = handle.0.wake.state.lock().unwrap().generation;
        let description = format!("{request:?}");
        let result = service::process_under_control(&host, Authority::default(), request);
        assert_eq!(
            handle.0.wake.state.lock().unwrap().generation,
            before,
            "read-only request woke the scheduler: {description}"
        );
        result
    };
    assert_eq!(
        without_wake(Request::PendingProposals {
            repository: repository.clone(),
            after: None,
            limit: 1,
        })
        .unwrap(),
        Response::Proposals(Vec::new())
    );
    let owner = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    let mut proposals = Vec::new();
    for (id, path) in [(1, &repository), (2, &repository), (3, &foreign_repository)] {
        let definition = Definition {
            name: format!("Read fixture {id}"),
            prompt: "A saved fixture, never dispatched".into(),
            agent: Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: path.clone(),
                    directory: path.clone(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                reasoning_effort: None,
                permission_mode: None,
            },
            when: crate::automations::When::Schedule(Schedule {
                pattern: SchedulePattern::Hourly { minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        };
        proposals.push(
            registry
                .lock()
                .unwrap()
                .propose_automation(
                    Uuid::from_u128(id),
                    owner.clone(),
                    definition.clone(),
                    definition,
                    DirectoryIdentity {
                        device: 1,
                        inode: id as u64,
                    },
                    None,
                    100,
                )
                .unwrap(),
        );
    }
    let before_model = registry.lock().unwrap().model().unwrap();
    assert_eq!(
        without_wake(Request::PendingProposals {
            repository: repository.clone(),
            after: None,
            limit: 1,
        })
        .unwrap(),
        Response::Proposals(vec![ProposalSummary::from(&proposals[0])])
    );
    assert_eq!(
        without_wake(Request::PendingProposals {
            repository: repository.clone(),
            after: Some(proposals[0].id),
            limit: 100,
        })
        .unwrap(),
        Response::Proposals(vec![ProposalSummary::from(&proposals[1])])
    );
    assert_eq!(
        without_wake(Request::PendingProposals {
            repository: foreign_repository,
            after: None,
            limit: 100,
        })
        .unwrap(),
        Response::Proposals(vec![ProposalSummary::from(&proposals[2])])
    );
    assert_eq!(
        without_wake(Request::Proposal {
            id: proposals[0].id
        })
        .unwrap(),
        Response::Proposal(Box::new(proposals[0].clone()))
    );
    let error = without_wake(Request::Proposal {
        id: Uuid::from_u128(4),
    })
    .unwrap_err();
    let service::Error::Invalid(message) = error else {
        panic!("a missing proposal must remain an invalid request: {error}");
    };
    assert_eq!(message, "The automation proposal is unavailable");
    {
        let registry = registry.lock().unwrap();
        assert_eq!(registry.model().unwrap(), before_model);
        for proposal in &proposals {
            assert_eq!(
                registry
                    .automation_proposal(proposal.id, None)
                    .unwrap()
                    .as_ref(),
                Some(proposal)
            );
        }
        assert!(registry.automations(None, 100).unwrap().is_empty());
    }
    // Windows watching notifications are told the project's pending
    // requests changed, so they need not poll for them.
    let (watching, unwatched) = {
        let mut host = host.lock().unwrap();
        let watching = host.register_client(1);
        let unwatched = host.register_client(2);
        host.watch_notifications(
            1,
            crate::notifications::Presence {
                window: "primary".into(),
                application: Default::default(),
                focused_target: None,
                sessions: Vec::new(),
                focused: None,
            },
        );
        (watching, unwatched)
    };
    // Everything sent so far, without waiting for more.
    let told = |delivery: &crate::host::delivery::DeliveryQueue| {
        delivery.close_after_drain();
        std::iter::from_fn(|| delivery.pop())
            .filter_map(|envelope| match envelope.into_message() {
                crate::terminal_ipc::ServerMessage::AutomationProposalsChanged { repository } => {
                    Some(repository)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let before = handle.0.wake.state.lock().unwrap().generation;
    let decision = Request::ResolveProposal {
        id: proposals[0].id,
        revision: proposals[0].revision,
        approved: false,
    };
    let mut declined = proposals[0].clone();
    declined.state = ProposalState::Declined;
    assert_eq!(
        service::process_under_control(&host, Authority::default(), decision.clone()).unwrap(),
        Response::Proposal(Box::new(declined.clone()))
    );
    assert_eq!(
        handle.0.wake.state.lock().unwrap().generation,
        before.wrapping_add(1),
        "a newly committed decision must still wake scheduling"
    );
    assert_eq!(told(&watching), std::slice::from_ref(&repository));
    assert!(told(&unwatched).is_empty());
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .automation_proposal(declined.id, None)
            .unwrap(),
        Some(declined.clone())
    );
    assert_eq!(
        without_wake(Request::Proposal { id: declined.id }).unwrap(),
        Response::Proposal(Box::new(declined.clone()))
    );
    assert_eq!(
        without_wake(decision).unwrap(),
        Response::Proposal(Box::new(declined)),
        "terminal decision replay does not commit another change"
    );
    assert_eq!(
        without_wake(Request::PendingProposals {
            repository,
            after: None,
            limit: 100
        })
        .unwrap(),
        Response::Proposals(vec![ProposalSummary::from(&proposals[1])])
    );
    assert!(
        registry
            .lock()
            .unwrap()
            .automations(None, 100)
            .unwrap()
            .is_empty(),
        "inspection and decline never create a schedule"
    );
    assert!(handle.0.workers.lock().unwrap().is_empty());
}

/// A handle over `registry`, stored at `path`, with no scheduler running.
fn idle_handle(
    host: &SharedHost,
    registry: &agent_execution::SharedRegistry,
    path: &std::path::Path,
) -> Handle {
    Handle(Arc::new(Inner {
        host: Arc::downgrade(host),
        registry: registry.clone(),
        root: path.parent().unwrap().join("prechecks"),
        wake: Wake::default(),
        workers: Mutex::default(),
        launching: Mutex::default(),
        cleanup: Mutex::new(None),
        attention: Mutex::default(),
        notifications: Mutex::default(),
        sign_in_notices: Mutex::default(),
        slots: Mutex::default(),
        unsent: Mutex::default(),
        unretired: Mutex::default(),
        command_triggers: Default::default(),
        trigger_file: Default::default(),
        command_in_flight: Default::default(),
    }))
}

/// A start refused for something that may pass, such as a folder that is
/// briefly missing, pauses an automation, but one answering prompts stays on
/// to try them again.
#[test]
fn an_automation_answering_prompts_stays_on_when_it_cannot_start() {
    use crate::{
        agent_execution::Destination,
        automations::{Definition, PromptScope, Schedule, SchedulePattern, When},
        host::agent_execution::tests::{fixture, isolated},
    };
    if isolated(
        "host::automations::broker::tests::an_automation_answering_prompts_stays_on_when_it_cannot_start",
    )
    .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let registry = agent_execution::registry(&host).unwrap();
    let handle = idle_handle(&host, &registry, &path);
    let project = spec.target.directory.clone();
    let away = project.with_extension("away");
    // Also where the daemon before left the run unsent.
    for (answers, left) in [(true, false), (false, false), (true, true), (false, true)] {
        let automation = service::create(
            &host,
            Definition {
                name: "Refused start fixture".into(),
                prompt: "Never sent".into(),
                agent: spec.clone(),
                when: When::Schedule(Schedule {
                    pattern: SchedulePattern::Hourly { minute: 0 },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                bot: Default::default(),
                visibility: None,
                session_mode: SessionMode::Reuse,
                reuse_minutes: None,
                account_chosen: false,
                command: None,
                precheck: None,
            },
        )
        .unwrap();
        let mut claim = {
            let mut registry = registry.lock().unwrap();
            let next = Some(crate::automations::Occurrence {
                due_ms: 300,
                local: "fixture".into(),
            });
            let enabled = registry
                .set_automation_enabled(automation.id, automation.revision, next, true, 100)
                .unwrap();
            registry
                .claim_automation(
                    enabled.id,
                    enabled.execution_revision,
                    None,
                    Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    200,
                )
                .unwrap()
        };
        if answers {
            // The fixture's provider isn't one that may answer prompts, so
            // the claimed definition is made one that does.
            claim.definition.when = When::PermissionPrompt {
                scope: PromptScope::Everywhere,
            };
            started_by_prompts(&registry.lock().unwrap(), &mut claim.firing);
        }
        let firing = claim.firing.id;
        if left && answers {
            let registry = registry.lock().unwrap();
            let mut saved = registry.automation(automation.id).unwrap();
            saved.definition.when = claim.definition.when.clone();
            registry
                .fixture_connection()
                .execute(
                    "UPDATE automations SET record=?2 WHERE id=?1",
                    [
                        automation.id.to_string(),
                        serde_json::to_string(&saved).unwrap(),
                    ],
                )
                .unwrap();
        }
        std::fs::rename(&project, &away).unwrap();
        let launched = if left {
            // Crash-interrupted unsent runs without a prior failure retry right away.
            let found = handle.retry_unsent(&host, 210);
            for unsent in handle.0.unsent.lock().unwrap().values_mut() {
                unsent.retry = Instant::now();
            }
            found.and_then(|_| handle.retry_unsent(&host, 220).map(|_| ()))
        } else {
            handle.launch(&host, claim)
        };
        std::fs::rename(&away, &project).unwrap();
        launched.unwrap();
        let registry = registry.lock().unwrap();
        let firing = registry.automation_firing(firing).unwrap();
        assert_eq!(firing.state, FiringState::Failed, "{firing:?}");
        assert!(firing.diagnostic.is_some());
        let automation = registry.automation(automation.id).unwrap();
        assert_eq!(automation.enabled, answers, "{automation:?}");
        assert_eq!(automation.active_firing, None);
    }
}

/// Has `firing`, which a fixture claimed by hand, be one that prompts started.
fn started_by_prompts(registry: &Registry, firing: &mut Firing) {
    firing.trigger = Trigger::PermissionPrompts {
        request: Uuid::new_v4(),
        prompts: 1,
    };
    let changed = registry
        .fixture_connection()
        .execute(
            "UPDATE automation_firings SET record=json_set(record, '$.trigger', json(?2))
             WHERE id=?1",
            [
                firing.id.to_string(),
                serde_json::to_string(&firing.trigger).unwrap(),
            ],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

/// As when it is first started, a folder problem met as a run is tried again
/// pauses an automation, unless that answers prompts.
#[test]
fn a_retry_without_its_folder_pauses_only_an_automation_that_answers_no_prompts() {
    use crate::{
        agent_execution::Destination,
        automations::{Definition, PromptScope, Schedule, SchedulePattern, When},
        host::agent_execution::{
            self,
            tests::{fixture, isolated},
        },
    };
    if isolated("host::automations::broker::tests::a_retry_without_its_folder_pauses_only_an_automation_that_answers_no_prompts").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let registry = agent_execution::registry(&host).unwrap();
    let handle = idle_handle(&host, &registry, &path);
    let project = spec.target.directory.clone();
    let away = project.with_extension("away");
    for answers in [true, false] {
        let automation = service::create(
            &host,
            Definition {
                name: "Refused retry fixture".into(),
                prompt: "Never sent".into(),
                agent: spec.clone(),
                when: When::Schedule(Schedule {
                    pattern: SchedulePattern::Hourly { minute: 0 },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                bot: Default::default(),
                visibility: None,
                session_mode: SessionMode::Reuse,
                reuse_minutes: None,
                account_chosen: false,
                precheck: None,
                command: None,
            },
        )
        .unwrap();
        let (firing, unsent) = {
            let mut registry = registry.lock().unwrap();
            let next = Some(crate::automations::Occurrence {
                due_ms: 300,
                local: "fixture".into(),
            });
            let enabled = registry
                .set_automation_enabled(automation.id, automation.revision, next, true, 100)
                .unwrap();
            let mut claim = registry
                .claim_automation(
                    enabled.id,
                    enabled.execution_revision,
                    None,
                    Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    200,
                )
                .unwrap();
            if answers {
                started_by_prompts(&registry, &mut claim.firing);
                // The fixture's provider isn't one that may answer prompts, so
                // the saved definition is made one that does.
                let mut saved = registry.automation(automation.id).unwrap();
                saved.definition.when = When::PermissionPrompt {
                    scope: PromptScope::Everywhere,
                };
                registry
                    .fixture_connection()
                    .execute(
                        "UPDATE automations SET record=?2 WHERE id=?1",
                        [saved.id.to_string(), serde_json::to_string(&saved).unwrap()],
                    )
                    .unwrap();
            }
            let unsent = registry.unsent_automation_run(&claim.firing).unwrap();
            (claim.firing, unsent.expect("the run is yet to be sent"))
        };
        let due = Unsent {
            failures: 1,
            retry: Instant::now(),
            starting: false,
        };
        std::fs::rename(&project, &away).unwrap();
        let retried = handle.retry_run(&host, &firing, unsent, Some(due), 300);
        std::fs::rename(&away, &project).unwrap();
        assert!(retried.unwrap().is_none());
        let registry = registry.lock().unwrap();
        let firing = registry.automation_firing(firing.id).unwrap();
        assert_eq!(firing.state, FiringState::Failed, "{firing:?}");
        let automation = registry.automation(automation.id).unwrap();
        assert_eq!(automation.enabled, answers, "{automation:?}");
        assert_eq!(automation.active_firing, None);
    }
}

/// A provider that exits under a run is known to be gone, so its automation
/// stays on and the next run goes on in the same chat. One answering prompts
/// only reads: its agent is closed, and the next prompt starts afresh.
#[test]
fn an_automation_answering_prompts_outlives_its_provider() {
    use crate::{
        agent_execution::Destination,
        automations::{Definition, PromptScope, Schedule, SchedulePattern, When},
        host::agent_execution::{
            self,
            tests::{fixture, isolated, settled},
        },
    };
    if isolated(
        "host::automations::broker::tests::an_automation_answering_prompts_outlives_its_provider",
    )
    .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let registry = agent_execution::registry(&host).unwrap();
    let handle = idle_handle(&host, &registry, &path);
    for answers in [true, false] {
        let mut definition = Definition {
            name: "Lost provider fixture".into(),
            prompt: "EXIT_NOW".into(),
            agent: spec.clone(),
            when: When::Schedule(Schedule {
                pattern: SchedulePattern::Hourly { minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: Default::default(),
            visibility: None,
            session_mode: SessionMode::Reuse,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
        };
        let automation = service::create(&host, definition.clone()).unwrap();
        let accepted = {
            let mut registry = registry.lock().unwrap();
            let enabled = registry
                .set_automation_enabled(
                    automation.id,
                    automation.revision,
                    Some(crate::automations::Occurrence {
                        due_ms: 300,
                        local: "fixture".into(),
                    }),
                    true,
                    100,
                )
                .unwrap();
            let mut claim = registry
                .claim_automation(
                    enabled.id,
                    enabled.execution_revision,
                    None,
                    Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    200,
                )
                .unwrap();
            if answers {
                started_by_prompts(&registry, &mut claim.firing);
                // The fixture's provider isn't one that may answer prompts,
                // so the saved definition is made one that does.
                definition.when = When::PermissionPrompt {
                    scope: PromptScope::Everywhere,
                };
                registry
                    .fixture_connection()
                    .execute(
                        "UPDATE automation_revisions SET definition=?2 WHERE automation=?1",
                        [
                            automation.id.to_string(),
                            serde_json::to_string(&definition).unwrap(),
                        ],
                    )
                    .unwrap();
            }
            claim.accepted.unwrap()
        };
        agent_execution::dispatch_accepted(&host, accepted.clone()).unwrap();
        let run = settled(&host, accepted.run.id);
        assert!(run.provider_exit().is_some(), "{run:?}");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let ended = loop {
            let firing = registry
                .lock()
                .unwrap()
                .reconcile_automation_run(run.id, 220)
                .unwrap()
                .unwrap();
            if firing.release_pending {
                handle
                    .release_run(&host, &firing, service::now().unwrap())
                    .unwrap();
            }
            let ended = registry.lock().unwrap().automation(automation.id).unwrap();
            if ended.active_firing.is_none() || !ended.enabled {
                break ended;
            }
            assert!(std::time::Instant::now() < deadline, "{ended:?}");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(ended.enabled && ended.blocked.is_none(), "{ended:?}");
        assert_eq!(ended.active_firing, None);
        let kept = (!answers).then_some(accepted.agent.id);
        assert_eq!(ended.reuse_agent, kept, "the chat the next run goes on in");
        let agent = registry.lock().unwrap().agent(accepted.agent.id).unwrap();
        assert_eq!(agent.closed, answers);
    }
}

/// An automation that goes on in the same chat, with no scheduler running.
struct OneChat {
    host: SharedHost,
    registry: agent_execution::SharedRegistry,
    root: std::path::PathBuf,
    handle: Handle,
    automation: crate::automations::Automation,
    due: crate::automations::Occurrence,
}

impl OneChat {
    fn new() -> Self {
        Self::with(SessionMode::Reuse, None)
    }

    /// One that runs `prompt`, or the fixture's own.
    fn with(session_mode: SessionMode, prompt: Option<&str>) -> Self {
        use crate::{
            agent_execution::Destination,
            automations::{Definition, Occurrence, Schedule, SchedulePattern, When},
        };
        let (host, request, path) = agent_execution::tests::fixture();
        let Destination::New(agent) = request.destination else {
            unreachable!()
        };
        let registry = agent_execution::registry(&host).unwrap();
        let handle = idle_handle(&host, &registry, &path);
        let automation = service::create(
            &host,
            Definition {
                name: "One chat fixture".into(),
                prompt: prompt.map_or(request.prompt, str::to_owned),
                agent,
                when: When::Schedule(Schedule {
                    pattern: SchedulePattern::Hourly { minute: 0 },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                visibility: None,
                session_mode,
                reuse_minutes: None,
                account_chosen: false,
                precheck: None,
                command: None,
                bot: Default::default(),
            },
        )
        .unwrap();
        let due = Occurrence {
            due_ms: 300,
            local: "fixture".into(),
        };
        let automation = registry
            .lock()
            .unwrap()
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(due.clone()),
                true,
                100,
            )
            .unwrap();
        Self {
            host,
            registry,
            root: path.parent().unwrap().to_owned(),
            handle,
            automation,
            due,
        }
    }

    /// Starts a run and hands it to its agent.
    fn start(&self, now: u64) -> crate::agent_execution::Accepted {
        self.start_with(None, now)
    }

    /// Starts a run with the `input` its trigger brought.
    fn start_with(&self, input: Option<&str>, now: u64) -> crate::agent_execution::Accepted {
        let current = self.saved();
        let accepted = self
            .registry
            .lock()
            .unwrap()
            .claim_automation(
                current.id,
                current.execution_revision,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                input,
                now,
            )
            .unwrap()
            .accepted
            .unwrap();
        agent_execution::dispatch_accepted(&self.host, accepted.clone()).unwrap();
        accepted
    }

    fn succeed(&self, now: u64) -> crate::agent_execution::Run {
        let run = agent_execution::tests::settled(&self.host, self.start(now).run.id);
        assert_eq!(
            run.state,
            crate::agent_execution::State::Succeeded,
            "{run:?}"
        );
        run
    }

    /// Runs once with the fixture's provider ending in the middle of it, as
    /// `flag` has it.
    fn cut_short(&self, flag: &str, now: u64) -> crate::agent_execution::Run {
        let flag = self.root.join(flag);
        std::fs::write(&flag, "").unwrap();
        let run = agent_execution::tests::settled(&self.host, self.start(now).run.id);
        std::fs::remove_file(flag).unwrap();
        let id = self.chat_id(run.agent);
        let chat = self.host.lock().unwrap().chats[&id].handle();
        soon("the provider ending", || chat.is_completed());
        run
    }

    fn firing(&self, run: crate::model::RunId) -> Firing {
        self.registry
            .lock()
            .unwrap()
            .reconcile_automation_run(run, 220)
            .unwrap()
            .unwrap()
    }

    /// Lets go of the ended `run`, whose provider can settle a little later,
    /// past the few seconds it gets to.
    fn release(&self, run: crate::model::RunId) -> crate::automations::Automation {
        let firing = self.firing(run);
        assert!(firing.release_pending, "{firing:?}");
        let now = service::now().unwrap() + 10_000;
        soon("the run being let go of", || {
            self.handle.release_run(&self.host, &firing, now).unwrap();
            let released = self.saved();
            assert!(
                released.enabled && released.blocked.is_none(),
                "{released:?}"
            );
            released.active_firing.is_none()
        });
        let released = self.saved();
        assert_eq!(released.next.as_ref(), Some(&self.due));
        released
    }

    /// As the person's press of its switch does.
    fn turn_on(&self) -> crate::automations::Automation {
        let off = self.saved();
        assert!(!off.enabled, "{off:?}");
        service::enabled(&self.host, off.id, off.revision, true, true, None).unwrap()
    }

    /// What the fixture's provider was sent so far.
    fn prompts(&self) -> String {
        std::fs::read_to_string(self.root.join("prompts")).unwrap()
    }

    fn saved(&self) -> crate::automations::Automation {
        self.registry
            .lock()
            .unwrap()
            .automation(self.automation.id)
            .unwrap()
    }

    fn chat_id(&self, agent: crate::model::AgentId) -> crate::model::TerminalId {
        let agent = self.registry.lock().unwrap().agent(agent).unwrap();
        agent.session.unwrap().id()
    }

    /// Ends the provider of `agent` as a crash ends it.
    fn end_provider(&self, agent: crate::model::AgentId) {
        let id = self.chat_id(agent);
        let chat = self.host.lock().unwrap().chats[&id].handle();
        let pid: libc::pid_t = std::fs::read_to_string(self.root.join("provider-pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: the PID names this fixture's own provider, which runs until
        // this signal ends it.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        soon("the provider ending", || chat.is_completed());
    }
}

fn soon(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "still not: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A mode chosen in a run's chat can wait for what the run left running. The
/// chat is busy until then rather than one that can't be closed, so the
/// automation stays on and lets go of it later.
#[test]
fn an_automation_stays_on_while_a_mode_chosen_in_its_chat_waits() {
    use crate::chat::Command;
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_stays_on_while_a_mode_chosen_in_its_chat_waits",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::with(SessionMode::Fresh, Some("LEAVE_DEV_SERVER"));
    std::fs::write(fixture.root.join("refuse-unlaunched-bypass"), "").unwrap();
    let run = fixture.succeed(200);
    let id = fixture.chat_id(run.agent);
    let chat = fixture.host.lock().unwrap().chats[&id].handle();
    let choose = |mode: &str| {
        chat.command(Command::SetPermissionMode { mode: mode.into() })
            .unwrap()
    };
    choose("bypassPermissions");
    soon("the mode waiting for the command", || {
        chat.mode_wait().is_some()
    });

    let firing = fixture.firing(run.id);
    // Past the few seconds in which a close may fail.
    let now = service::now().unwrap() + 10_000;
    assert!(
        !fixture
            .handle
            .release_run(&fixture.host, &firing, now)
            .unwrap()
    );
    let kept = fixture.saved();
    assert!(kept.enabled && kept.blocked.is_none(), "{kept:?}");
    assert_eq!(kept.active_firing, Some(firing.id));
    assert!(!chat.is_completed());

    choose("plan");
    fixture.release(run.id);
}

/// A chat to go on in can lose its provider just after a run is done, before
/// the run is let go of. Nothing was cut off, so the run stays a success, the
/// automation stays on, and the next run has the chat to open again.
#[test]
fn an_automation_keeps_its_chat_once_its_provider_ended_after_a_run() {
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_keeps_its_chat_once_its_provider_ended_after_a_run",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::new();
    let first = fixture.succeed(200);
    fixture.end_provider(first.agent);

    assert_eq!(fixture.release(first.id).reuse_agent, Some(first.agent));
    assert_eq!(fixture.firing(first.id).state, FiringState::Succeeded);
    assert_eq!(fixture.start(400).agent.id, first.agent);
}

/// A chat is sent the automation's instructions once, and then only what is
/// new, for as long as its provider's record has them. Changed ones are sent
/// whole again, and said to be in place of the others.
#[test]
fn a_chat_is_sent_its_instructions_once() {
    use crate::chat::run_again;
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::a_chat_is_sent_its_instructions_once",
    )
    .is_some()
    {
        return;
    }
    const RULES: &str = "Look at the release";
    let fixture = OneChat::with(SessionMode::Reuse, Some(RULES));
    std::fs::write(fixture.root.join("capture-user-frames"), "").unwrap();
    let id = fixture.automation.id;
    let message = |frame: &str| {
        let frame: serde_json::Value = serde_json::from_str(frame).unwrap();
        let content = &frame["message"]["content"];
        content
            .as_str()
            .or_else(|| content[0]["text"].as_str())
            .unwrap()
            .to_owned()
    };
    let frames = || std::fs::read_to_string(fixture.root.join("user-frames")).unwrap();
    const REPLY: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done"}]}}"#;
    // The fixture's provider keeps no conversation.
    let agent = std::cell::Cell::new(None);
    let save = |extra: &str| {
        let chat = fixture.chat_id(agent.get().unwrap());
        let handle = fixture.host.lock().unwrap().chats[&chat].handle();
        let conversation = handle.confirmed_session_id().unwrap();
        let project = fixture.automation.definition.agent.target.directory.clone();
        let project: String = project
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let history = fixture.root.join("home/.claude/projects").join(project);
        std::fs::create_dir_all(&history).unwrap();
        let mut parent = None::<String>;
        let mut saved = String::new();
        for line in frames()
            .lines()
            .flat_map(|sent| [sent, REPLY])
            .chain((!extra.is_empty()).then_some(extra))
        {
            let uuid = Uuid::new_v4().to_string();
            let mut record: serde_json::Value = serde_json::from_str(line).unwrap();
            record["uuid"] = uuid.clone().into();
            record["parentUuid"] = parent.into();
            record["sessionId"] = conversation.clone().into();
            record["timestamp"] = "2026-12-01T00:00:00Z".into();
            saved.push_str(&format!("{record}\n"));
            parent = Some(uuid);
        }
        std::fs::write(history.join(format!("{conversation}.jsonl")), saved).unwrap();
    };
    let mut now = 200;
    let mut run = |input: Option<&str>| {
        now += 100;
        let accepted = fixture.start_with(input, now);
        let run = agent_execution::tests::settled(&fixture.host, accepted.run.id);
        assert_eq!(
            run.state,
            crate::agent_execution::State::Succeeded,
            "{run:?}"
        );
        let first = agent.replace(Some(run.agent));
        assert!(first.is_none_or(|first| first == run.agent), "one chat");
        fixture.release(run.id);
        // What is kept of the run is the whole of it.
        let kept = fixture
            .registry
            .lock()
            .unwrap()
            .agent_request(run.id)
            .unwrap();
        (kept.prompt, message(frames().lines().last().unwrap()))
    };

    let (_, sent) = run(Some("v1 is out"));
    assert_eq!(sent, format!("{RULES}\n\nv1 is out"));
    let (_, sent) = run(None);
    assert_eq!(sent, RULES, "nothing says that the chat has them");

    save("");
    let (kept, sent) = run(Some("v2 is out"));
    assert_eq!(sent, run_again::of(id, Some("v2 is out")));
    assert_eq!(kept, format!("{RULES}\n\nv2 is out"));
    save("");
    assert_eq!(run(None).1, run_again::of(id, None));

    save(r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"So far"}}"#);
    assert_eq!(run(None).1, RULES, "the chat was summarized");

    save("");
    let edit = |prompt: &str| {
        let mut registry = fixture.registry.lock().unwrap();
        let (current, identity) = registry.automation_for_start(id).unwrap();
        let mut definition = current.definition.clone();
        definition.prompt = prompt.into();
        let edited = registry
            .edit_automation(id, current.revision, definition, 150, identity)
            .unwrap();
        if !edited.enabled {
            registry
                .set_automation_enabled(id, edited.revision, Some(fixture.due.clone()), true, 150)
                .unwrap();
        }
    };
    edit("Only report");
    assert_eq!(run(None).1, run_again::replacing("Only report"));
    save("");
    assert_eq!(run(None).1, run_again::of(id, None));
    edit(RULES);
    save("");
    assert_eq!(run(None).1, run_again::replacing(RULES));

    // It can read them again, as it is told to where it has lost them, also
    // without an open project, as the bots of none are.
    let (authority, other) = {
        let mut registry = fixture.registry.lock().unwrap();
        let session = registry
            .agent(agent.get().unwrap())
            .unwrap()
            .session
            .unwrap()
            .id();
        let (own, identity) = registry.automation_for_start(id).unwrap();
        let other = registry
            .create_automation(own.definition.clone(), 160, identity)
            .unwrap();
        registry
            .apply(&crate::workspace_model::ModelEdit::CloseProject {
                repository: own.definition.agent.target.repository,
            })
            .unwrap();
        (
            registry.retained_agent_authority(session).unwrap(),
            other.id,
        )
    };
    let show = |id| {
        service::process_under_control(
            &fixture.host,
            authority.clone(),
            crate::automations::Request::Show { id },
        )
    };
    let crate::automations::Response::Automation(own) = show(id).unwrap() else {
        panic!("it is shown");
    };
    assert_eq!(own.definition.prompt, RULES);
    assert!(show(other).is_err(), "another's are not its to read");
}

/// So can one that a daemon started since doesn't host.
#[test]
fn an_automation_keeps_its_chat_when_the_daemon_restarted_after_a_run() {
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_keeps_its_chat_when_the_daemon_restarted_after_a_run",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::new();
    let run = fixture.succeed(200);
    let id = fixture.chat_id(run.agent);
    fixture.end_provider(run.agent);
    let unhosted = fixture.host.lock().unwrap().chats.remove(&id);
    assert!(unhosted.is_some());

    assert_eq!(fixture.release(run.id).reuse_agent, Some(run.agent));
    assert_eq!(fixture.firing(run.id).state, FiringState::Succeeded);
}

/// A provider that ends between two runs takes nothing with it: the next run
/// waits, unsent, to open its chat again. Where that never works, the run
/// fails, and the one after it starts a new chat.
#[test]
fn an_automation_starts_a_new_chat_when_its_last_one_cannot_be_opened_again() {
    use crate::agent_execution::State;
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_starts_a_new_chat_when_its_last_one_cannot_be_opened_again",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::new();
    let first = fixture.succeed(200);
    assert_eq!(fixture.release(first.id).reuse_agent, Some(first.agent));
    fixture.end_provider(first.agent);

    let second = fixture.start(400);
    assert_eq!(second.agent.id, first.agent);
    soon("the run coming back unsent", || {
        fixture.firing(second.run.id).retry_cause().is_some()
    });
    let unsent = fixture
        .registry
        .lock()
        .unwrap()
        .agent_run(second.run.id)
        .unwrap();
    assert_eq!((unsent.state, unsent.started_ms), (State::Accepted, None));
    // As once it has been tried often enough.
    agent_execution::give_up_unsent(&fixture.host, &unsent, "Gave up".into()).unwrap();

    let released = fixture.release(second.run.id);
    assert_eq!(released.reuse_agent, None);
    assert!(
        !fixture
            .registry
            .lock()
            .unwrap()
            .agent(first.agent)
            .unwrap()
            .closed,
        "its conversation stays in the run history"
    );

    let third = fixture.succeed(600);
    assert_ne!(third.agent, first.agent);
    agent_execution::reconcile_agent_run(&fixture.host, &third, true).unwrap();
}

/// A window opened on that last chat's saved history after a daemon restart
/// doesn't hold the automation up, and keeps its page.
#[cfg(target_os = "linux")]
#[test]
fn an_automation_starts_a_new_chat_while_a_window_shows_its_last_ones_history() {
    use crate::{agent_execution::HostedSession, host::provider_shutdown_tests::HistoryPage};
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_starts_a_new_chat_while_a_window_shows_its_last_ones_history",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::new();
    let first = fixture.succeed(200);
    assert_eq!(fixture.release(first.id).reuse_agent, Some(first.agent));
    fixture.end_provider(first.agent);
    let second = fixture.start(400);
    soon("the run coming back unsent", || {
        fixture.firing(second.run.id).retry_cause().is_some()
    });
    let (source, unsent) = {
        let registry = fixture.registry.lock().unwrap();
        let Some(HostedSession::Chat(source)) = registry.agent(first.agent).unwrap().session else {
            unreachable!()
        };
        (source, registry.agent_run(second.run.id).unwrap())
    };
    agent_execution::give_up_unsent(&fixture.host, &unsent, "Gave up".into()).unwrap();
    // The daemon that ran it stopped; a window of the next one reads it.
    agent_execution::stopped(&fixture.host, &source).unwrap();
    let unhosted = fixture.host.lock().unwrap().chats.remove(&source.id);
    assert!(unhosted.is_some());
    let page = HistoryPage::open(&fixture.host, &source);

    assert_eq!(fixture.release(second.run.id).reuse_agent, None);
    assert!(page.is_open(&fixture.host));

    let third = fixture.succeed(600);
    assert_ne!(third.agent, first.agent);
    agent_execution::reconcile_agent_run(&fixture.host, &third, true).unwrap();
}

/// Why a chat can't be let go of is for the log. The person turns the
/// automation on again, which leaves them the chat.
#[test]
fn an_automation_whose_chat_cannot_be_closed_goes_on_once_turned_on() {
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_whose_chat_cannot_be_closed_goes_on_once_turned_on",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::new();
    let mut run = fixture.succeed(200);
    fixture.end_provider(run.agent);
    // As if its provider had ended in the middle of the run.
    run.state = crate::agent_execution::State::Failed;
    fixture
        .registry
        .lock()
        .unwrap()
        .fixture_connection()
        .execute(
            "UPDATE agent_runs SET state='failed',record=?2 WHERE id=?1",
            [run.id.to_string(), serde_json::to_string(&run).unwrap()],
        )
        .unwrap();
    let firing = fixture.firing(run.id);
    assert!(firing.release_pending, "{firing:?}");
    let now = service::now().unwrap() + 10_000;
    soon("the automation being paused", || {
        fixture
            .handle
            .release_run(&fixture.host, &firing, now)
            .unwrap();
        !fixture.saved().enabled
    });
    assert_eq!(
        fixture.saved().blocked.as_deref(),
        Some("Its last chat can't be used again.")
    );

    fixture.turn_on();
    soon("the run being let go of", || {
        fixture
            .handle
            .release_run(&fixture.host, &firing, now)
            .unwrap();
        fixture.saved().active_firing.is_none()
    });
    let on = fixture.saved();
    assert!(on.enabled && on.blocked.is_none(), "{on:?}");
    assert_eq!(on.reuse_agent, None);
}

/// A provider stopped only for now, to be started again in the same chat, has
/// not ended: the automation goes on in that chat.
#[test]
fn an_automation_keeps_a_chat_whose_provider_is_only_stopped_for_now() {
    use crate::daemon::owned_children::DetachedWork;
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_keeps_a_chat_whose_provider_is_only_stopped_for_now",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::new();
    let run = fixture.succeed(200);
    let id = fixture.chat_id(run.agent);
    let chat = fixture.host.lock().unwrap().chats[&id].handle();

    soon("the idle provider stopping", || {
        // It can be busy for a moment more.
        chat.try_retire_idle_provider(chat.resident_generation(), DetachedWork::Spare)
            .unwrap_or(false)
    });
    soon("the provider being parked", || chat.provider_parked());
    let released = fixture.release(run.id);
    assert_eq!(released.reuse_agent, Some(run.agent));
}

/// A chat whose provider crashes under every run would spend one at each
/// occurrence, so the second in a row pauses its automation. Once a person
/// ends the chat, the automation is theirs to enable, with a new chat.
#[test]
fn an_automation_stops_when_its_provider_crashes_in_two_runs_in_a_row() {
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_stops_when_its_provider_crashes_in_two_runs_in_a_row",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::new();
    let mut first = fixture.succeed(200);
    assert_eq!(fixture.release(first.id).reuse_agent, Some(first.agent));
    let second = fixture.cut_short("crash-mid-turn", 400);
    assert_eq!(second.agent, first.agent);
    assert!(second.provider_exit().is_some(), "{second:?}");
    // As if the run before it had crashed too. This fixture's provider can't
    // open its chat again to do so.
    first.state = second.state;
    first.result = second.result.clone();
    fixture
        .registry
        .lock()
        .unwrap()
        .fixture_connection()
        .execute(
            "UPDATE agent_runs SET state='failed',record=?2 WHERE id=?1",
            [first.id.to_string(), serde_json::to_string(&first).unwrap()],
        )
        .unwrap();

    let firing = fixture.firing(second.id);
    // Looked at again on every later tick, it says the same.
    for _ in 0..2 {
        let now = service::now().unwrap();
        fixture
            .handle
            .release_run(&fixture.host, &firing, now)
            .unwrap();
        let paused = fixture.saved();
        assert!(!paused.enabled, "{paused:?}");
        assert_eq!(paused.blocked.as_deref(), Some(EXITED_AGAIN));
        assert_eq!(paused.active_firing, Some(firing.id));
    }

    let agent = fixture
        .registry
        .lock()
        .unwrap()
        .agent(second.agent)
        .unwrap();
    agent_execution::close_owned(
        &fixture.host,
        &agent.origin,
        agent.id,
        None,
        crate::chat::StopCause::Cagents,
    )
    .unwrap();
    let now = service::now().unwrap();
    fixture
        .handle
        .release_run(&fixture.host, &firing, now)
        .unwrap();
    let ended = fixture.saved();
    assert!(!ended.enabled && ended.blocked.is_none(), "{ended:?}");
    assert_eq!((ended.active_firing, ended.reuse_agent), (None, None));
}

/// A provider that ends without a failure leaves open what became of the run,
/// so the automation stops. A person turning it on is all it takes: they keep
/// the chat, nothing of the run is sent again, and the next one starts anew.
#[test]
fn an_automation_stops_when_a_run_in_its_chat_is_interrupted() {
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_stops_when_a_run_in_its_chat_is_interrupted",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::new();
    let run = fixture.cut_short("exit-before-result", 200);
    assert_eq!(
        run.state,
        crate::agent_execution::State::Interrupted,
        "{run:?}"
    );
    let firing = fixture.firing(run.id);
    let now = service::now().unwrap();
    fixture
        .handle
        .release_run(&fixture.host, &firing, now)
        .unwrap();
    let paused = fixture.saved();
    assert!(!paused.enabled && paused.blocked.is_some(), "{paused:?}");
    assert_eq!(paused.active_firing, Some(firing.id));

    // A helper that a restart couldn't reach may still be at it.
    {
        use crate::daemon::holder_registry::{self as holders, Kind};
        let agent = fixture.registry.lock().unwrap().agent(run.agent).unwrap();
        let chat = fixture.chat_id(run.agent);
        let native = holders::directory(Kind::Native).unwrap();
        crate::secure_file::prepare_private_directory(&native).unwrap();
        let process = holders::Process::read(std::process::id() as i32).unwrap();
        let helper = holders::Record {
            version: 4,
            build: Some(holders::BuildIdentity::current(Kind::Native)),
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: crate::daemon::read_boot_id().unwrap(),
            terminal: chat,
            holder: process.clone(),
            root: process,
        };
        let record = fixture.host.lock().unwrap().chats.remove(&chat).unwrap();
        helper.create(&native).unwrap();
        assert!(agent_execution::may_be_at_work(&fixture.host, &agent));
        helper.remove_record(&native).unwrap();
        assert!(!agent_execution::may_be_at_work(&fixture.host, &agent));
        fixture.host.lock().unwrap().chats.insert(chat, record);
    }

    let prompts = fixture.prompts();
    fixture.turn_on();
    soon("the run being let go of", || {
        fixture
            .handle
            .release_run(&fixture.host, &firing, now)
            .unwrap();
        fixture.saved().active_firing.is_none()
    });
    let on = fixture.saved();
    assert!(on.enabled && on.blocked.is_none(), "{on:?}");
    assert_eq!(on.reuse_agent, None);
    assert_eq!(fixture.prompts(), prompts);
    {
        let registry = fixture.registry.lock().unwrap();
        assert!(registry.automation_chat_detached(run.agent).unwrap());
        assert!(!registry.agent(run.agent).unwrap().closed);
    }
    let next = fixture.succeed(600);
    assert_ne!(next.agent, run.agent);
    agent_execution::reconcile_agent_run(&fixture.host, &next, true).unwrap();
}

/// One that is stopped can be removed as it is. Its chat is the person's.
#[test]
fn an_automation_stopped_at_a_run_can_be_removed() {
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_stopped_at_a_run_can_be_removed",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::new();
    let run = fixture.cut_short("exit-before-result", 200);
    let firing = fixture.firing(run.id);
    let stopped = fixture.saved();
    assert!(
        stopped.blocked.is_some() && firing.release_pending,
        "{stopped:?}"
    );
    service::remove(&fixture.host, stopped.id, stopped.revision).unwrap();
    let registry = fixture.registry.lock().unwrap();
    assert!(registry.automation(stopped.id).is_err());
    assert!(registry.automation_update_blockers().unwrap().is_empty());
    let firing = registry.automation_firing(firing.id).unwrap();
    assert!(!firing.release_pending, "{firing:?}");
    assert!(registry.automation_chat_detached(run.agent).unwrap());
    assert!(!registry.agent(run.agent).unwrap().closed);
}

/// So can one that keeps the chat of an earlier run, as when it was the first
/// command of the next that was cut off.
#[test]
fn an_automation_stopped_with_a_chat_it_keeps_can_be_removed() {
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_stopped_with_a_chat_it_keeps_can_be_removed",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::new();
    let run = fixture.succeed(200);
    let mut stopped = fixture.release(run.id);
    assert_eq!(stopped.reuse_agent, Some(run.agent));
    stopped.enabled = false;
    stopped.blocked = Some("Its first command was cut off.".into());
    fixture
        .registry
        .lock()
        .unwrap()
        .fixture_connection()
        .execute(
            "UPDATE automations SET record=?2, enabled=0 WHERE id=?1",
            [
                stopped.id.to_string(),
                serde_json::to_string(&stopped).unwrap(),
            ],
        )
        .unwrap();
    service::remove(&fixture.host, stopped.id, stopped.revision).unwrap();
    let registry = fixture.registry.lock().unwrap();
    assert!(registry.automation(stopped.id).is_err());
    assert!(registry.automation_chat_detached(run.agent).unwrap());
    assert!(!registry.agent(run.agent).unwrap().closed);
}

/// An agent can still be at the work of a run that was lost sight of. Turning
/// the automation on leaves it at that, and no run starts beside it, also where
/// the person opened the chat first or turns the automation off in between.
#[test]
fn an_automation_turned_on_waits_for_the_agent_of_its_lost_run() {
    use crate::{
        agent_execution::{State, Update},
        automations::{Occurrence, SkipReason},
    };
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::an_automation_turned_on_waits_for_the_agent_of_its_lost_run",
    )
    .is_some()
    {
        return;
    }
    let fixture = OneChat::with(SessionMode::Reuse, Some("HOLD_CLEANUP_BUSY"));
    let accepted = fixture.start(200);
    soon("the provider beginning its held turn", || {
        fixture.root.join("cleanup-busy").exists()
    });
    {
        let mut registry = fixture.registry.lock().unwrap();
        let current = registry.agent_run(accepted.run.id).unwrap();
        let lost = Update::Finished {
            state: State::Interrupted,
            result: Default::default(),
        };
        registry
            .update_agent_run(current.id, current.revision, lost, 210)
            .unwrap();
    }
    let firing = fixture.firing(accepted.run.id);
    assert!(fixture.saved().blocked.is_some());

    let now = service::now().unwrap();
    let release = || {
        fixture
            .handle
            .release_run(&fixture.host, &firing, now)
            .unwrap();
        fixture.saved()
    };
    {
        let mut registry = fixture.registry.lock().unwrap();
        let agent = registry.agent(accepted.run.agent).unwrap();
        registry
            .open_automation_pane(agent.id, agent.session.as_ref().unwrap())
            .unwrap();
        assert!(registry.automation_chat_detached(agent.id).unwrap());
    }
    assert_eq!(release().active_firing, Some(firing.id));
    let on = fixture.turn_on();
    service::enabled(&fixture.host, on.id, on.revision, false, false, None).unwrap();
    assert_eq!(release().active_firing, Some(firing.id));
    let on = fixture.turn_on();
    let held = release();
    assert!(held.enabled && held.blocked.is_none(), "{held:?}");
    assert_eq!(held.active_firing, Some(firing.id));
    let due = on.next.unwrap();
    let after = Occurrence {
        due_ms: due.due_ms + 1,
        local: "after".into(),
    };
    let beside = fixture
        .registry
        .lock()
        .unwrap()
        .claim_automation(
            held.id,
            held.execution_revision,
            Some(&due),
            Trigger::Scheduled {
                occurrence: due.clone(),
            },
            Some(after),
            false,
            None,
            due.due_ms,
        )
        .unwrap();
    assert_eq!(beside.firing.skip, Some(SkipReason::Overlap));

    std::fs::write(fixture.root.join("cleanup-release"), "").unwrap();
    soon("the run being let go of", || {
        release().active_firing.is_none()
    });
    assert!(fixture.saved().enabled);
    let registry = fixture.registry.lock().unwrap();
    assert!(!registry.agent(accepted.run.agent).unwrap().closed);
}

#[test]
fn busy_cleanup_preserves_schedule_and_never_reenables_explicit_pause() {
    use crate::{
        agent_execution::{Destination, State, Update},
        automations::{Definition, Schedule, SchedulePattern, SkipReason},
        host::agent_execution::{
            self,
            tests::{fixture, isolated},
        },
    };
    if isolated("host::automations::broker::tests::busy_cleanup_preserves_schedule_and_never_reenables_explicit_pause").is_some() {
            return;
        }
    let (host, request, path) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let registry = agent_execution::registry(&host).unwrap();
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(&host),
        registry: registry.clone(),
        root: path.parent().unwrap().join("prechecks"),
        wake: Wake::default(),
        workers: Mutex::default(),
        launching: Mutex::default(),
        cleanup: Mutex::new(None),
        attention: Mutex::default(),
        notifications: Mutex::default(),
        sign_in_notices: Mutex::default(),
        slots: Mutex::default(),
        unsent: Mutex::default(),
        unretired: Mutex::default(),
        command_triggers: Default::default(),
        trigger_file: Default::default(),
        command_in_flight: Default::default(),
    }));
    // Exercise both retire-on-idle and retain-for-reuse policies. Each uses
    // a real offline native actor held busy beyond the cleanup grace.
    for mode in [SessionMode::Fresh, SessionMode::Reuse] {
        for pause in [false, true] {
            let root = path.parent().unwrap();
            let _ = std::fs::remove_file(root.join("cleanup-release"));
            let _ = std::fs::remove_file(root.join("cleanup-busy"));
            let automation = service::create(
                &host,
                Definition {
                    name: "Busy cleanup fixture".into(),
                    prompt: "HOLD_CLEANUP_BUSY".into(),
                    agent: spec.clone(),
                    when: crate::automations::When::Schedule(Schedule {
                        pattern: SchedulePattern::Hourly { minute: 0 },
                        timezone: "UTC".into(),
                    }),
                    builtin: None,
                    bot: Default::default(),
                    visibility: None,
                    session_mode: mode,
                    reuse_minutes: None,
                    account_chosen: false,
                    command: None,
                    precheck: None,
                },
            )
            .unwrap();
            let due = crate::automations::Occurrence {
                due_ms: 300,
                local: "fixture".into(),
            };
            let enabled = registry
                .lock()
                .unwrap()
                .set_automation_enabled(
                    automation.id,
                    automation.revision,
                    Some(due.clone()),
                    true,
                    100,
                )
                .unwrap();
            let claim = registry
                .lock()
                .unwrap()
                .claim_automation(
                    enabled.id,
                    enabled.execution_revision,
                    None,
                    Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    200,
                )
                .unwrap();
            let accepted = claim.accepted.unwrap();
            agent_execution::dispatch_accepted(&host, accepted.clone()).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !root.join("cleanup-busy").exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the provider never began its held turn {mode:?}: {:?}",
                    registry.lock().unwrap().agent_run(accepted.run.id)
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            // A terminal execution result does not prove its native actor
            // is idle. Keep that distinction explicit at the model seam.
            // Read and finish the run under one hold, so a provider
            // observation committed in between cannot stale the revision.
            let current = {
                let mut registry = registry.lock().unwrap();
                let current = registry.agent_run(accepted.run.id).unwrap();
                registry
                    .update_agent_run(
                        current.id,
                        current.revision,
                        Update::Finished {
                            state: State::Failed,
                            result: Default::default(),
                        },
                        210,
                    )
                    .unwrap()
            };
            let firing = registry
                .lock()
                .unwrap()
                .reconcile_automation_run(current.id, 220)
                .unwrap()
                .unwrap();
            let prompts = std::fs::read_to_string(root.join("prompts")).unwrap();
            assert!(
                !handle.release_run(&host, &firing, 10_000).unwrap(),
                "busy cleanup released the held run {mode:?}"
            );
            // Each failure prints the automation: its `blocked` diagnostic
            // names the cleanup error that paused it (#7853).
            let retained = registry.lock().unwrap().automation(automation.id).unwrap();
            assert!(
                retained.enabled && retained.blocked.is_none(),
                "busy cleanup paused {mode:?}: {retained:?}"
            );
            assert_eq!(retained.next, Some(due.clone()));
            assert_eq!(retained.active_firing, Some(firing.id));
            let next = crate::automations::Occurrence {
                due_ms: 400,
                local: "next".into(),
            };
            let overlap = registry
                .lock()
                .unwrap()
                .claim_automation(
                    enabled.id,
                    enabled.execution_revision,
                    Some(&due),
                    Trigger::Scheduled {
                        occurrence: due.clone(),
                    },
                    Some(next.clone()),
                    false,
                    None,
                    300,
                )
                .unwrap();
            assert_eq!(overlap.firing.skip, Some(SkipReason::Overlap));
            assert!(
                overlap.accepted.is_none(),
                "overlapping firing started a run {mode:?}"
            );
            if pause {
                registry
                    .lock()
                    .unwrap()
                    .set_automation_enabled(enabled.id, enabled.revision, None, false, 310)
                    .unwrap();
                assert!(
                    !handle.release_run(&host, &firing, 10_001).unwrap(),
                    "paused busy cleanup released the held run {mode:?}"
                );
                let paused = registry.lock().unwrap().automation(enabled.id).unwrap();
                assert!(
                    !paused.enabled,
                    "busy cleanup re-enabled {mode:?}: {paused:?}"
                );
            }
            std::fs::write(root.join("cleanup-release"), "release").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                handle.release_run(&host, &firing, 10_002).unwrap();
                let observed = registry.lock().unwrap().automation(enabled.id).unwrap();
                assert!(
                    pause || observed.enabled,
                    "cleanup unexpectedly paused {mode:?}: {observed:?}"
                );
                if observed.active_firing.is_none() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "idle actor did not release {mode:?}: {observed:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let finished = registry.lock().unwrap().automation(enabled.id).unwrap();
            assert_eq!(finished.enabled, !pause);
            assert_eq!(finished.next, if pause { None } else { Some(next) });
            let history = registry
                .lock()
                .unwrap()
                .automation_firing(firing.id)
                .unwrap();
            assert_eq!(history.state, FiringState::Failed);
            assert!(
                !history.release_pending,
                "released firing still pending {mode:?}: {history:?}"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("prompts")).unwrap(),
                prompts
            );
            if !pause {
                let next = finished.next.as_ref().unwrap();
                let resumed = registry
                    .lock()
                    .unwrap()
                    .claim_automation(
                        finished.id,
                        finished.execution_revision,
                        Some(next),
                        Trigger::Scheduled {
                            occurrence: next.clone(),
                        },
                        Some(crate::automations::Occurrence {
                            due_ms: 500,
                            local: "later".into(),
                        }),
                        false,
                        None,
                        400,
                    )
                    .unwrap()
                    .accepted
                    .expect("future schedule should remain runnable");
                assert_eq!(
                    resumed.agent.id == accepted.agent.id,
                    mode == SessionMode::Reuse
                );
                agent_execution::dispatch_accepted(&host, resumed.clone()).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    let run = registry.lock().unwrap().agent_run(resumed.run.id).unwrap();
                    if run.state.is_terminal() {
                        assert_eq!(run.state, State::Succeeded, "{mode:?}: {run:?}");
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the next scheduled run never settled {mode:?}: {run:?}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(
                    std::fs::read_to_string(root.join("prompts")).unwrap(),
                    format!("{prompts}prompt\n")
                );
                let latest = registry
                    .lock()
                    .unwrap()
                    .latest_agent_run(resumed.agent.id)
                    .unwrap();
                agent_execution::reconcile_agent_run(&host, &latest, true).unwrap();
            }
            if mode == SessionMode::Reuse {
                let latest = registry
                    .lock()
                    .unwrap()
                    .latest_agent_run(accepted.agent.id)
                    .unwrap();
                agent_execution::reconcile_agent_run(&host, &latest, true).unwrap();
            } else {
                // Releasing a fresh run stopped its provider and kept the
                // conversation in its workspace as history (#7600).
                let registry = registry.lock().unwrap();
                assert!(!registry.agent(accepted.agent.id).unwrap().closed);
                assert!(registry.agent_process_ended(accepted.agent.id).unwrap());
            }
        }
    }
}

#[test]
fn scheduler_retries_a_panicked_tick_and_stops() {
    let directory = tempfile::tempdir().unwrap();
    let host = crate::host::service::test_host();
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(&host),
        registry: Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        )),
        root: directory.path().into(),
        wake: Wake::default(),
        workers: Mutex::default(),
        launching: Mutex::default(),
        cleanup: Mutex::new(None),
        attention: Mutex::default(),
        notifications: Mutex::default(),
        sign_in_notices: Mutex::default(),
        slots: Mutex::default(),
        unsent: Mutex::default(),
        unretired: Mutex::default(),
        command_triggers: Default::default(),
        trigger_file: Default::default(),
        command_in_flight: Default::default(),
    }));
    let (reported, received) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let mut ticks = 0;
        handle.run_with(|host| {
            ticks += 1;
            if ticks == 1 {
                handle.0.wake.notify();
                let _guard = host.lock().unwrap();
                let _reentrant = host.lock().unwrap();
                unreachable!();
            }
            let _guard = host.lock().unwrap();
            handle.0.wake.state.lock().unwrap().stopped = true;
            reported.send(ticks).unwrap();
            Ok(Some(Duration::ZERO))
        });
    });
    assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
    thread.join().unwrap();
}

#[test]
fn empty_scheduler_waits_for_an_event_instead_of_a_fixed_tick() {
    let directory = tempfile::tempdir().unwrap();
    let host = crate::host::service::test_host();
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(&host),
        registry: Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        )),
        root: directory.path().into(),
        wake: Wake::default(),
        workers: Mutex::default(),
        launching: Mutex::default(),
        cleanup: Mutex::new(None),
        attention: Mutex::default(),
        notifications: Mutex::default(),
        sign_in_notices: Mutex::default(),
        slots: Mutex::default(),
        unsent: Mutex::default(),
        unretired: Mutex::default(),
        command_triggers: Default::default(),
        trigger_file: Default::default(),
        command_in_flight: Default::default(),
    }));
    let wake = handle.clone();
    let (reported, received) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let mut ticks = 0;
        handle.run_with(|_| {
            ticks += 1;
            reported.send(ticks).unwrap();
            if ticks == 2 {
                handle.0.wake.state.lock().unwrap().stopped = true;
            }
            Ok(None)
        });
    });
    assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
    assert!(
        received.recv_timeout(Duration::from_millis(100)).is_err(),
        "an empty scheduler must not create a periodic wake"
    );
    wake.wake();
    assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
    thread.join().unwrap();
}

#[test]
fn a_tick_with_nothing_scheduled_or_owned_sets_no_deadline() {
    use crate::{
        host::model::Registry,
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    };
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::a_tick_with_nothing_scheduled_or_owned_sets_no_deadline",
    )
    .is_some()
    {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        HostSessionProof {
            host_session_id: HostSessionId::new("test"),
            boot_id: BootId::new("test"),
            host_incarnation: HostIncarnation::new("test"),
        },
    )));
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(&host),
        registry: Arc::new(Mutex::new(registry)),
        root: directory.path().join("prechecks"),
        wake: Wake::default(),
        workers: Mutex::default(),
        launching: Mutex::default(),
        cleanup: Mutex::new(None),
        attention: Mutex::default(),
        notifications: Mutex::default(),
        sign_in_notices: Mutex::default(),
        slots: Mutex::default(),
        unsent: Mutex::default(),
        unretired: Mutex::default(),
        command_triggers: Default::default(),
        trigger_file: Default::default(),
        command_in_flight: Default::default(),
    }));
    assert_eq!(handle.tick(&host).unwrap(), None);
}

#[test]
fn update_write_gate_defers_precheck_observation_without_blocking_scheduler_shutdown() {
    use crate::{
        host::model::Registry,
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, ProjectKind},
        workspace_model::ModelEdit,
    };
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::update_write_gate_defers_precheck_observation_without_blocking_scheduler_shutdown",
    )
    .is_some()
    {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: "/fixture".into(),
            name: "Fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let definition = serde_json::from_value(serde_json::json!({
            "name":"Pending check", "prompt":"Fixture prompt",
            "agent":{"provider":"Claude","account":null,"target":{"repository":"/fixture","directory":"/fixture","channel":null},"surface":"Chat","model":null,"permission_mode":null},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":{"command":"exit 0","timeout_seconds":1}
        })).unwrap();
    let automation = registry
        .create_automation(
            definition,
            100,
            crate::automations::DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let host = Arc::new(crate::host::state::HostLock::new(HostState::new(
        HostSessionProof {
            host_session_id: HostSessionId::new("test"),
            boot_id: BootId::new("test"),
            host_incarnation: HostIncarnation::new("test"),
        },
    )));
    let registry = Arc::new(Mutex::new(registry));
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(&host),
        registry: registry.clone(),
        root: directory.path().join("prechecks"),
        wake: Wake::default(),
        workers: Mutex::default(),
        launching: Mutex::default(),
        cleanup: Mutex::new(None),
        attention: Mutex::default(),
        notifications: Mutex::default(),
        sign_in_notices: Mutex::default(),
        slots: Mutex::default(),
        unsent: Mutex::default(),
        unretired: Mutex::default(),
        command_triggers: Default::default(),
        trigger_file: Default::default(),
        command_in_flight: Default::default(),
    }));
    save_unconfirmed_owner(&handle.0.root, &claim.firing);
    let gate = host.lock().unwrap().control_gate.clone();
    let exclusive = gate.exclusive();
    assert_eq!(
        handle.tick(&host).unwrap(),
        Some(Duration::from_millis(250))
    );
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .automation_firing(claim.firing.id)
            .unwrap()
            .state,
        FiringState::Prechecking
    );
    drop(exclusive);
    handle.tick(&host).unwrap();
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .automation_firing(claim.firing.id)
            .unwrap()
            .state,
        FiringState::Interrupted,
        "after admission releases, the missing cleanup receipt is observed honestly"
    );
}

#[test]
fn automation_attention_keeps_new_edges_durable_without_backfilling_acknowledged_history() {
    use crate::{
        agent_execution::{State, Update},
        automations::DirectoryIdentity,
        host::model::Registry,
        model::ProjectKind,
        workspace_model::ModelEdit,
    };
    let directory = tempfile::tempdir().unwrap();
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: "/fixture".into(),
            name: "Fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let definition = serde_json::from_value(serde_json::json!({
            "name":"Fixture", "prompt":"Fixture prompt",
            "agent":{"provider":"Claude","account":null,"target":{"repository":"/fixture","directory":"/fixture","channel":null},"surface":"Chat","model":null,"permission_mode":null},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":null
        })).unwrap();
    let automation = registry
        .create_automation(
            definition,
            100,
            DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let accepted = claim.accepted.unwrap();
    assert!(
        registry
            .pending_automation_attention(100)
            .unwrap()
            .is_empty()
    );
    let run = registry
        .update_agent_run(
            accepted.run.id,
            1,
            Update::Started {
                provider_key: "turn".into(),
            },
            300,
        )
        .unwrap();
    let run = registry
        .update_agent_run(run.id, run.revision, Update::Waiting, 400)
        .unwrap();
    let first = registry
        .pending_automation_attention(100)
        .unwrap()
        .remove(0);
    assert!(registry.ack_automation_attention(first.receipt).unwrap());
    assert!(
        registry
            .pending_automation_attention(100)
            .unwrap()
            .is_empty()
    );
    let run = registry
        .update_agent_run(run.id, run.revision, Update::Resumed, 500)
        .unwrap();
    let run = registry
        .update_agent_run(run.id, run.revision, Update::Waiting, 600)
        .unwrap();
    let second = registry
        .pending_automation_attention(100)
        .unwrap()
        .remove(0);
    assert_ne!(first.event.evidence.key, second.event.evidence.key);
    assert_eq!(first.event.target(), second.event.target());
    assert!(!registry.ack_automation_attention(first.receipt).unwrap());
    assert_eq!(
        registry.pending_automation_attention(100).unwrap()[0].receipt,
        second.receipt
    );
    registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Interrupted,
                result: Default::default(),
            },
            700,
        )
        .unwrap();
    let finished = registry
        .pending_automation_attention(100)
        .unwrap()
        .remove(0);
    assert_eq!(
        finished.event.evidence.kind,
        crate::notifications::Kind::Interrupted
    );
    assert_eq!(
        finished.event.source_session(),
        None,
        "pre-attachment evidence needs no fabricated session"
    );
    assert!(!registry.ack_automation_attention(second.receipt).unwrap());
    assert!(registry.ack_automation_attention(finished.receipt).unwrap());
    assert!(
        registry
            .pending_automation_attention(100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn stopped_notification_journal_keeps_no_run_receipt_and_scheduler_control_progress() {
    use crate::{
        automations::DirectoryIdentity, host::model::Registry, model::ProjectKind,
        workspace_model::ModelEdit,
    };
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().to_owned();
    let mut model = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    model
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let definition = serde_json::from_value(serde_json::json!({
            "name":"Private fixture", "prompt":"Private fixture prompt",
            "agent":{"provider":"Codex","account":null,"target":{"repository":repository,"directory":repository,"placement":null},"surface":"Chat","model":null,"permission_mode":null,"reasoning_effort":null},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":null
        })).unwrap();
    let automation = model
        .create_automation(
            definition,
            100,
            DirectoryIdentity {
                device: 1,
                inode: 1,
            },
        )
        .unwrap();
    model
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(crate::automations::Occurrence {
                due_ms: 60_000,
                local: "fixture".into(),
            }),
            true,
            200,
        )
        .unwrap();
    model
        .apply(&ModelEdit::CloseProject { repository })
        .unwrap();
    let before = model.pending_automation_notifications(100).unwrap();
    assert_eq!(before.len(), 1);
    let host = crate::host::service::test_host();
    // This is the actual stopped-enqueue behavior, not a fake successful
    // journal receipt. No notification thread/portal/provider is started.
    let (notifications, _) = crate::host::notifications::Handle::inert_for_test();
    host.services().set_notifications(Some(notifications));
    let registry = Arc::new(Mutex::new(model));
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(&host),
        registry: registry.clone(),
        root: directory.path().join("prechecks"),
        wake: Wake::default(),
        workers: Mutex::default(),
        launching: Mutex::default(),
        cleanup: Mutex::new(None),
        attention: Mutex::default(),
        notifications: Mutex::default(),
        sign_in_notices: Mutex::default(),
        slots: Mutex::default(),
        unsent: Mutex::default(),
        unretired: Mutex::default(),
        command_triggers: Default::default(),
        trigger_file: Default::default(),
        command_in_flight: Default::default(),
    }));
    let control = host.lock().unwrap().control_gate.clone();
    let exclusive = control.exclusive();
    assert_eq!(
        handle.tick(&host).unwrap(),
        Some(Duration::from_millis(250))
    );
    drop(exclusive);
    let delay = handle.tick(&host).unwrap().unwrap();
    assert!(delay > Duration::ZERO && delay <= notifications::RETRY);
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .pending_automation_notifications(100)
            .unwrap(),
        before
    );
    assert!(
        registry
            .lock()
            .unwrap()
            .active_automation_firings()
            .unwrap()
            .is_empty()
    );
    assert!(
        registry
            .lock()
            .unwrap()
            .due_automations(service::now().unwrap(), 4)
            .unwrap()
            .is_empty()
    );
    assert!(handle.0.workers.lock().unwrap().is_empty());
    assert_eq!(
        handle.0.wake.state.lock().unwrap().generation,
        0,
        "journal progress uses the existing finite wait, not read-triggered wakes"
    );
    assert!(
        handle.0.attention.lock().unwrap().in_flight.is_empty(),
        "a no-run event cannot invent AgentRun attention"
    );
}
#[path = "history_tests.rs"]
mod history_tests;

/// One an earlier version kept out of the window has to be there to be
/// answered.
#[test]
fn a_tick_shows_a_run_already_waiting() {
    use crate::{
        agent_execution::{HostedSession, Update},
        automations::Visibility,
        model::{BootId, CardId, HostIncarnation, HostSessionId, HostSessionProof, TerminalId},
    };
    if agent_execution::tests::isolated(
        "host::automations::broker::tests::a_tick_shows_a_run_already_waiting",
    )
    .is_some()
    {
        return;
    }
    let (_directory, host, handle, automation) = manual_precheck_fixture();
    let registry = &handle.0.registry;
    let card = {
        let mut registry = registry.lock().unwrap();
        let mut definition = automation.definition.clone();
        definition.visibility = Some(Visibility::Headless);
        definition.precheck = None;
        let automation = registry
            .edit_automation(
                automation.id,
                automation.revision,
                definition,
                110,
                crate::automations::DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        let accepted = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap()
            .accepted
            .unwrap();
        let mut session = crate::chat::fresh_session(
            crate::agent::Provider::Claude,
            TerminalId::new(),
            accepted.agent.spec.target.directory.clone(),
            &crate::account::Account::system(crate::agent::Provider::Claude),
        )
        .unwrap();
        session.proof = Some(HostSessionProof {
            host_session_id: HostSessionId::new("waiting-fixture"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("host"),
        });
        registry
            .bind_agent(accepted.agent.id, None, HostedSession::Chat(session))
            .unwrap();
        let started = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "fixture-turn".into(),
                },
                210,
            )
            .unwrap();
        registry
            .update_agent_run(started.id, started.revision, Update::Waiting, 220)
            .unwrap();
        CardId::from_uuid(accepted.agent.id.as_uuid())
    };
    let panes = || {
        registry
            .lock()
            .unwrap()
            .pane_view(card)
            .unwrap()
            .map_or(0, |view| view.panes.len())
    };
    assert_eq!(panes(), 0);
    handle.tick(&host).unwrap();
    assert_eq!(panes(), 1);
    handle.tick(&host).unwrap();
    assert_eq!(panes(), 1);
}

#[test]
fn crash_recovered_accepted_firing_retries_immediately_while_failed_firing_backs_off() {
    use crate::{
        agent_execution::Destination,
        automations::{AWAITING_RETRY, Definition, Schedule, SchedulePattern, When},
        host::agent_execution::{
            self,
            tests::{fixture, isolated, settled},
        },
    };
    if isolated(
        "host::automations::broker::tests::crash_recovered_accepted_firing_retries_immediately_while_failed_firing_backs_off",
    )
    .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let registry = agent_execution::registry(&host).unwrap();
    let handle = idle_handle(&host, &registry, &path);

    let make_accepted = |name: &str| {
        let automation = service::create(
            &host,
            Definition {
                name: name.into(),
                prompt: "Read the owned fixture".into(),
                agent: spec.clone(),
                when: When::Schedule(Schedule {
                    pattern: SchedulePattern::Hourly { minute: 0 },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                bot: Default::default(),
                visibility: None,
                session_mode: SessionMode::Fresh,
                reuse_minutes: None,
                account_chosen: false,
                precheck: None,
                command: None,
            },
        )
        .unwrap();
        let mut store = registry.lock().unwrap();
        let enabled = store
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(crate::automations::Occurrence {
                    due_ms: 300,
                    local: "fixture".into(),
                }),
                true,
                100,
            )
            .unwrap();
        store
            .claim_automation(
                enabled.id,
                enabled.execution_revision,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap()
    };

    // 1. Crash-recovered firing (waits_for() == None) dispatches immediately on
    //    the first retry_unsent tick without sleeping 15s.
    let recovered = make_accepted("Crash-recovered firing");
    let recovered_run = recovered.accepted.as_ref().unwrap().run.id;
    assert_eq!(recovered.firing.waits_for(), None);
    let delay = handle.retry_unsent(&host, 210).unwrap();
    assert_eq!(delay, None);
    {
        let unsent = handle.0.unsent.lock().unwrap();
        let state = unsent
            .get(&recovered_run)
            .expect("recovered run tracked as starting");
        assert!(state.starting);
        assert_eq!(state.failures, 0);
    }
    let finished = settled(&host, recovered_run);
    assert_eq!(
        finished.state,
        crate::agent_execution::State::Succeeded,
        "{finished:?}"
    );
    registry
        .lock()
        .unwrap()
        .reconcile_automation_run(recovered_run, 215)
        .unwrap();

    // 2. Firing with prior dispatch failure (AWAITING_RETRY) still backs off.
    let failed = make_accepted("Previously failed firing");
    let failed_accepted = failed.accepted.as_ref().unwrap();
    {
        let mut store = registry.lock().unwrap();
        assert!(store.claim_agent_dispatch(failed_accepted, 220).unwrap());
        assert!(
            store
                .take_back_unsent_automation_run(&failed_accepted.run, "fixture failure", None)
                .unwrap()
        );
        let saved_firing = store.automation_firing(failed.firing.id).unwrap();
        assert_eq!(saved_firing.waits_for(), Some(AWAITING_RETRY));
    }
    let backoff = handle.retry_unsent(&host, 225).unwrap();
    assert!(
        backoff.is_some_and(|delay| delay > Duration::from_secs(5)),
        "failed firing must back off, got {backoff:?}"
    );
    assert!(
        registry
            .lock()
            .unwrap()
            .agent_run_is_queued(failed_accepted.run.id)
            .unwrap()
    );
    {
        let unsent = handle.0.unsent.lock().unwrap();
        let state = unsent
            .get(&failed_accepted.run.id)
            .expect("failed run queued for backoff");
        assert!(!state.starting);
        assert_eq!(state.failures, 1);
    }

    // 3. In-flight off-schedule firing in `launching` is skipped by retry_unsent.
    let in_flight = make_accepted("In-flight off-schedule firing");
    let in_flight_run = in_flight.accepted.as_ref().unwrap().run.id;
    handle
        .0
        .launching
        .lock()
        .unwrap()
        .insert(in_flight.firing.id);
    let _ = handle.retry_unsent(&host, 230).unwrap();
    handle
        .0
        .launching
        .lock()
        .unwrap()
        .remove(&in_flight.firing.id);
    assert!(
        registry
            .lock()
            .unwrap()
            .agent_run_is_queued(in_flight_run)
            .unwrap()
    );
    assert!(!handle.0.unsent.lock().unwrap().contains_key(&in_flight_run));
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "a precheck needs a subreaper to prove its executor's tree is gone, which Darwin lacks (#4045)"
)]
fn unlaunched_precheck_claim_runs_once_after_restart_for_manual_scheduled_and_merge() {
    use crate::{
        agent_execution::Destination,
        automations::{
            Definition, Occurrence, Precheck, PromptScope, Schedule, SchedulePattern, SkipReason,
            When, merges::Merge,
        },
        host::agent_execution::tests::{fixture, isolated},
    };
    use std::{io::Write, os::unix::fs::OpenOptionsExt};

    if isolated(
        "host::automations::broker::tests::unlaunched_precheck_claim_runs_once_after_restart_for_manual_scheduled_and_merge",
    )
    .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let project = spec.target.directory.clone();
    let registry = agent_execution::registry(&host).unwrap();
    let now = service::now().unwrap();

    for kind in ["manual", "scheduled", "merge"] {
        let observation = format!("obs-{kind}");
        let when = if kind == "merge" {
            When::PullRequestMerged {
                scope: PromptScope::Project,
            }
        } else {
            When::Schedule(Schedule {
                pattern: SchedulePattern::Hourly { minute: 0 },
                timezone: "UTC".into(),
            })
        };
        let automation = service::create(
            &host,
            Definition {
                name: format!("Unlaunched {kind}"),
                prompt: "Must never launch a provider".into(),
                agent: spec.clone(),
                when,
                builtin: None,
                bot: Default::default(),
                visibility: None,
                session_mode: SessionMode::Fresh,
                reuse_minutes: None,
                account_chosen: false,
                command: None,
                precheck: Some(Precheck {
                    command: format!("printf 'checked\\n' >> {observation}; exit 1"),
                    timeout_seconds: 5,
                }),
            },
        )
        .unwrap();

        // Commit the claim in Prechecking without launching a Worker,
        // simulating daemon loss right after claim commit.
        let claim = {
            let mut store = registry.lock().unwrap();
            match kind {
                "manual" => {
                    // Manual runs even while the automation itself is disabled.
                    assert!(!automation.enabled);
                    store
                        .claim_automation(
                            automation.id,
                            automation.execution_revision,
                            None,
                            Trigger::Manual {
                                request: Uuid::new_v4(),
                            },
                            None,
                            true,
                            None,
                            now,
                        )
                        .unwrap()
                }
                "scheduled" => {
                    let due = Occurrence {
                        due_ms: now,
                        local: "2026-01-01T00:00".into(),
                    };
                    let next = Occurrence {
                        due_ms: now + 3_600_000,
                        local: "2026-01-01T01:00".into(),
                    };
                    let enabled = store
                        .set_automation_enabled(
                            automation.id,
                            automation.revision,
                            Some(due.clone()),
                            true,
                            now,
                        )
                        .unwrap();
                    store
                        .claim_automation(
                            enabled.id,
                            enabled.execution_revision,
                            Some(&due),
                            Trigger::Scheduled {
                                occurrence: due.clone(),
                            },
                            Some(next),
                            false,
                            None,
                            now,
                        )
                        .unwrap()
                }
                "merge" => {
                    let enabled = store
                        .set_event_automation_enabled(
                            automation.id,
                            automation.revision,
                            true,
                            true,
                            now,
                        )
                        .unwrap();
                    let merge = Merge {
                        project: project.clone(),
                        repository: "owner/code".into(),
                        number: 42,
                        title: "Merged fixture".into(),
                        url: "https://github.com/owner/code/pull/42".into(),
                        merged_at: "2026-01-01T00:00:00Z".into(),
                        merged_ms: 1,
                        worktree: project.clone(),
                        branch: "fixture".into(),
                        uncommitted: Some(false),
                    };
                    store
                        .claim_automation(
                            enabled.id,
                            enabled.execution_revision,
                            None,
                            merge.trigger(Uuid::new_v4()),
                            None,
                            false,
                            Some(&merge.input()),
                            now,
                        )
                        .unwrap()
                }
                _ => unreachable!(),
            }
        };
        assert_eq!(claim.firing.state, FiringState::Prechecking);
        assert!(claim.accepted.is_none());

        let handle = idle_handle(&host, &registry, &path);
        if kind == "scheduled" {
            // Also exercise pre-lease partial files (request + staging temp)
            // left by a crash inside prepare_launch before creating lease.
            crate::secure_file::prepare_private_directory(&handle.0.root).unwrap();
            let partial = handle.0.root.join(claim.firing.id.to_string());
            crate::secure_file::prepare_private_directory(&partial).unwrap();
            for name in ["request".to_owned(), format!(".request-{}", Uuid::new_v4())] {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(partial.join(name))
                    .unwrap()
                    .write_all(b"{}")
                    .unwrap();
            }
        }

        assert!(
            handle
                .observe_precheck(&host, &claim.firing, now + 10)
                .unwrap(),
            "{kind}: unlaunched precheck must launch and request polling"
        );
        assert!(
            handle
                .0
                .workers
                .lock()
                .unwrap()
                .contains_key(&claim.firing.id)
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let current = registry
                .lock()
                .unwrap()
                .automation_firing(claim.firing.id)
                .unwrap();
            if current.state == FiringState::Skipped {
                assert_eq!(current.skip, Some(SkipReason::PrecheckExit));
                assert!(current.run.is_none());
                break;
            }
            assert!(
                !matches!(
                    current.state,
                    FiringState::Failed | FiringState::Interrupted
                ),
                "{kind}: recovered precheck settled unexpectedly: {current:?}"
            );
            assert!(
                Instant::now() < deadline,
                "{kind}: recovered precheck did not finish: {current:?}"
            );
            handle.observe_precheck(&host, &current, now + 20).unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        let saved = registry.lock().unwrap().automation(automation.id).unwrap();
        assert_eq!(saved.active_firing, None);
        assert_eq!(saved.blocked, None);
        assert!(
            registry
                .lock()
                .unwrap()
                .automation_update_blockers()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            std::fs::read_to_string(project.join(&observation)).unwrap(),
            "checked\n",
            "{kind}: precheck must execute once"
        );
        // Subsequent scheduler tick must not repeat the check.
        handle.tick(&host).unwrap();
        assert_eq!(
            std::fs::read_to_string(project.join(&observation)).unwrap(),
            "checked\n",
            "{kind}: tick must not repeat the recovered precheck"
        );
    }
}

#[test]
fn unlaunched_precheck_claim_honors_cancel_and_disable_without_running() {
    use crate::{
        agent_execution::Destination,
        automations::{
            Definition, Occurrence, Precheck, PromptScope, Schedule, SchedulePattern, SkipReason,
            When, merges::Merge,
        },
        host::agent_execution::tests::{fixture, isolated},
    };

    if isolated(
        "host::automations::broker::tests::unlaunched_precheck_claim_honors_cancel_and_disable_without_running",
    )
    .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let Destination::New(spec) = request.destination else {
        unreachable!()
    };
    let project = spec.target.directory.clone();
    let registry = agent_execution::registry(&host).unwrap();
    let handle = idle_handle(&host, &registry, &path);
    let now = service::now().unwrap();
    let cleanup_evidence = |firing_id: Uuid| -> Option<String> {
        let db = rusqlite::Connection::open(&path).unwrap();
        rusqlite::OptionalExtension::optional(db.query_row(
            "SELECT evidence FROM automation_precheck_history_cleanup WHERE firing=?1",
            [firing_id.to_string()],
            |row| row.get(0),
        ))
        .unwrap()
    };
    let make_definition = |name: &str, when: When| Definition {
        name: name.into(),
        prompt: "Must never run".into(),
        agent: spec.clone(),
        when,
        builtin: None,
        bot: Default::default(),
        visibility: None,
        session_mode: SessionMode::Fresh,
        reuse_minutes: None,
        account_chosen: false,
        command: None,
        precheck: Some(Precheck {
            command: "printf 'ran\\n' >> obs-never; exit 1".into(),
            timeout_seconds: 5,
        }),
    };

    // 1. Cancel requested before restart settles directly to Cancelled.
    let manual = service::create(
        &host,
        make_definition(
            "Cancelled unlaunched",
            When::Schedule(Schedule {
                pattern: SchedulePattern::Hourly { minute: 0 },
                timezone: "UTC".into(),
            }),
        ),
    )
    .unwrap();
    let cancelled_firing = {
        let mut store = registry.lock().unwrap();
        let claim = store
            .claim_automation(
                manual.id,
                manual.execution_revision,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                now,
            )
            .unwrap();
        store
            .cancel_unstarted_automation_firing(manual.id, claim.firing.id, now + 5)
            .unwrap()
    };
    assert!(cancelled_firing.cancel_requested);
    assert!(
        !handle
            .observe_precheck(&host, &cancelled_firing, now + 10)
            .unwrap()
    );
    {
        let store = registry.lock().unwrap();
        let settled = store.automation_firing(cancelled_firing.id).unwrap();
        assert_eq!(settled.state, FiringState::Cancelled);
        let saved = store.automation(manual.id).unwrap();
        assert_eq!((saved.active_firing, saved.blocked), (None, None));
        assert!(store.automation_update_blockers().unwrap().is_empty());
    }
    assert_eq!(
        cleanup_evidence(cancelled_firing.id).as_deref(),
        Some("not_launched")
    );

    // 2. Disabling a merge automation before recovery skips without running.
    let merge_auto = service::create(
        &host,
        make_definition(
            "Disabled merge unlaunched",
            When::PullRequestMerged {
                scope: PromptScope::Project,
            },
        ),
    )
    .unwrap();
    let disabled_firing = {
        let mut store = registry.lock().unwrap();
        let enabled = store
            .set_event_automation_enabled(merge_auto.id, merge_auto.revision, true, true, now)
            .unwrap();
        let merge = Merge {
            project: project.clone(),
            repository: "owner/code".into(),
            number: 99,
            title: "Disabled merge".into(),
            url: "https://github.com/owner/code/pull/99".into(),
            merged_at: "2026-01-01T00:00:00Z".into(),
            merged_ms: 1,
            worktree: project.clone(),
            branch: "fixture".into(),
            uncommitted: Some(false),
        };
        let claim = store
            .claim_automation(
                enabled.id,
                enabled.execution_revision,
                None,
                merge.trigger(Uuid::new_v4()),
                None,
                false,
                Some(&merge.input()),
                now,
            )
            .unwrap();
        store
            .set_event_automation_enabled(enabled.id, enabled.revision, false, false, now + 5)
            .unwrap();
        claim.firing
    };
    assert!(
        !handle
            .observe_precheck(&host, &disabled_firing, now + 10)
            .unwrap()
    );
    {
        let store = registry.lock().unwrap();
        let settled = store.automation_firing(disabled_firing.id).unwrap();
        assert_eq!(settled.state, FiringState::Skipped);
        assert_eq!(settled.skip, Some(SkipReason::DefinitionChanged));
        let saved = store.automation(merge_auto.id).unwrap();
        assert_eq!((saved.active_firing, saved.blocked), (None, None));
    }
    assert_eq!(
        cleanup_evidence(disabled_firing.id).as_deref(),
        Some("not_launched")
    );

    // 3. Disabling and re-enabling a scheduled automation bumps
    //    execution_revision, so the stale unlaunched firing skips without running.
    let scheduled = service::create(
        &host,
        make_definition(
            "Revision-bumped unlaunched",
            When::Schedule(Schedule {
                pattern: SchedulePattern::Hourly { minute: 0 },
                timezone: "UTC".into(),
            }),
        ),
    )
    .unwrap();
    let stale_firing = {
        let mut store = registry.lock().unwrap();
        let due = Occurrence {
            due_ms: now,
            local: "2026-01-01T00:00".into(),
        };
        let next = Occurrence {
            due_ms: now + 3_600_000,
            local: "2026-01-01T01:00".into(),
        };
        let enabled = store
            .set_automation_enabled(
                scheduled.id,
                scheduled.revision,
                Some(due.clone()),
                true,
                now,
            )
            .unwrap();
        let claim = store
            .claim_automation(
                enabled.id,
                enabled.execution_revision,
                Some(&due),
                Trigger::Scheduled {
                    occurrence: due.clone(),
                },
                Some(next.clone()),
                false,
                None,
                now,
            )
            .unwrap();
        let disabled = store
            .set_automation_enabled(enabled.id, enabled.revision, None, false, now + 5)
            .unwrap();
        let reenabled = store
            .set_automation_enabled(disabled.id, disabled.revision, Some(next), true, now + 6)
            .unwrap();
        assert!(reenabled.enabled);
        assert_ne!(reenabled.execution_revision, claim.firing.revision);
        claim.firing
    };
    assert!(
        !handle
            .observe_precheck(&host, &stale_firing, now + 10)
            .unwrap()
    );
    {
        let store = registry.lock().unwrap();
        let settled = store.automation_firing(stale_firing.id).unwrap();
        assert_eq!(settled.state, FiringState::Skipped);
        assert_eq!(settled.skip, Some(SkipReason::DefinitionChanged));
        let saved = store.automation(scheduled.id).unwrap();
        assert_eq!((saved.active_firing, saved.blocked), (None, None));
        assert!(saved.enabled);
    }
    assert_eq!(
        cleanup_evidence(stale_firing.id).as_deref(),
        Some("not_launched")
    );
    assert!(
        !project.join("obs-never").exists(),
        "none of the cancelled, disabled, or superseded firings may run"
    );
}

#[test]
fn unreadable_lease_stays_interrupted_and_blocks_updates() {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};

    let cases: &[&str] = if unsafe { libc::geteuid() } != 0 {
        &["world-readable", "dangling-symlink", "unreadable"]
    } else {
        &["world-readable", "dangling-symlink"]
    };
    for &case in cases {
        let (_directory, host, handle, automation) = manual_precheck_fixture();
        let (claim, launching) = handle
            .claim_manual(
                automation.id,
                1,
                Uuid::new_v4(),
                None,
                true,
                None,
                None,
                None,
                &AccountRoute::Saved,
                200,
            )
            .unwrap();
        drop(launching);
        crate::secure_file::prepare_private_directory(&handle.0.root).unwrap();
        let directory = handle.0.root.join(claim.firing.id.to_string());
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let lease = directory.join("lease");
        match case {
            "world-readable" => {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&lease)
                    .unwrap();
                std::fs::set_permissions(&lease, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            "dangling-symlink" => {
                symlink(handle.0.root.join("missing"), &lease).unwrap();
            }
            "unreadable" => {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&lease)
                    .unwrap();
                std::fs::set_permissions(&lease, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            !handle.observe_precheck(&host, &claim.firing, 300).unwrap(),
            "case {case}"
        );
        let (interrupted, audit_count) = {
            let registry = handle.0.registry.lock().unwrap();
            let firing = registry.automation_firing(claim.firing.id).unwrap();
            assert_eq!(firing.state, FiringState::Interrupted, "case {case}");
            let saved = registry.automation(automation.id).unwrap();
            assert_eq!(saved.active_firing, Some(firing.id), "case {case}");
            assert!(saved.blocked.is_some(), "case {case}");
            assert_eq!(
                registry.automation_update_blockers().unwrap().len(),
                1,
                "case {case}"
            );
            let count = registry
                .automation_audit(automation.id, None, 20)
                .unwrap()
                .events
                .len();
            (firing, count)
        };
        assert!(lease.symlink_metadata().is_ok(), "case {case}");
        // Repeated observation stays interrupted without duplicating audit entries.
        assert!(
            !handle.observe_precheck(&host, &interrupted, 400).unwrap(),
            "case {case}"
        );
        let registry = handle.0.registry.lock().unwrap();
        assert_eq!(
            registry.automation_firing(interrupted.id).unwrap().state,
            FiringState::Interrupted
        );
        assert_eq!(registry.automation_update_blockers().unwrap().len(), 1);
        assert_eq!(
            registry
                .automation_audit(automation.id, None, 20)
                .unwrap()
                .events
                .len(),
            audit_count
        );
    }
}

#[test]
fn already_stuck_unlaunched_precheck_comes_free_without_reboot() {
    use crate::{
        automations::{DirectoryIdentity, LifecycleCause, Occurrence},
        host::model::Registry,
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, ProjectKind},
        workspace_model::ModelEdit,
    };
    use std::{
        io::Write,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };

    for legacy_synthetic in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let db_path = directory.path().join("model.sqlite3");
        let mut model = Registry::at(&db_path).unwrap();
        model
            .apply(&ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Stuck fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let meta = project.metadata().unwrap();
        let identity = DirectoryIdentity {
            device: meta.dev(),
            inode: meta.ino(),
        };
        let definition = serde_json::from_value(serde_json::json!({
            "name": "Stuck check",
            "prompt": "Must never run",
            "agent": {
                "provider": "Claude",
                "account": null,
                "target": {"repository": project, "directory": project, "channel": null},
                "surface": "Chat",
                "model": null,
                "permission_mode": null
            },
            "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
            "session_mode": "fresh",
            "precheck": {"command": "printf 'ran\\n' >> obs; exit 1", "timeout_seconds": 5}
        }))
        .unwrap();
        let automation = model.create_automation(definition, 100, identity).unwrap();
        let enabled = model
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(Occurrence {
                    due_ms: u64::MAX / 2,
                    local: "2099-01-01T00:00".into(),
                }),
                true,
                150,
            )
            .unwrap();
        let claim = model
            .claim_automation(
                enabled.id,
                enabled.execution_revision,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        // Simulate an earlier daemon blocking this firing as Interrupted.
        model
            .interrupt_automation_precheck(
                claim.firing.id,
                "cagents can't tell whether its first command has ended. Restarting the computer it runs on clears this".into(),
                250,
            )
            .unwrap();
        let interrupted = model.automation_firing(claim.firing.id).unwrap();
        assert_eq!(interrupted.state, FiringState::Interrupted);
        assert_eq!(model.automation_update_blockers().unwrap().len(), 1);
        let pending_before = model.pending_automation_notifications(100).unwrap();
        assert_eq!(pending_before.len(), 1);
        assert_eq!(
            pending_before[0].event().cause,
            LifecycleCause::PrecheckInterrupted
        );
        assert_eq!(pending_before[0].event().firing, Some(interrupted.id));

        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("stuck-recovery"),
            boot_id: BootId::new("same-boot"),
            host_incarnation: HostIncarnation::new("stuck-recovery"),
        });
        state.install_model(model);
        let host = Arc::new(HostLock::new(state));
        let registry = agent_execution::registry(&host).unwrap();
        let root = directory.path().join("prechecks");
        let firing_dir = root.join(interrupted.id.to_string());
        if legacy_synthetic {
            // Era 1: synthetic started (pid: 0, start: 0) + b"null" lease in same boot.
            crate::secure_file::prepare_private_directory(&root).unwrap();
            crate::secure_file::prepare_private_directory(&firing_dir).unwrap();
            let started = serde_json::json!({
                "firing": interrupted.id,
                "revision": interrupted.revision,
                "boot": crate::daemon::read_boot_id().unwrap(),
                "pid": 0,
                "start": 0,
            });
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(firing_dir.join("started"))
                .unwrap()
                .write_all(&serde_json::to_vec(&started).unwrap())
                .unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(firing_dir.join("lease"))
                .unwrap()
                .write_all(b"null")
                .unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(firing_dir.join("request"))
                .unwrap()
                .write_all(b"{}")
                .unwrap();
        }
        let handle = Handle(Arc::new(Inner {
            host: Arc::downgrade(&host),
            registry: registry.clone(),
            root: root.clone(),
            wake: Wake::default(),
            workers: Mutex::default(),
            launching: Mutex::default(),
            cleanup: Mutex::new(None),
            attention: Mutex::default(),
            notifications: Mutex::default(),
            sign_in_notices: Mutex::default(),
            slots: Mutex::default(),
            unsent: Mutex::default(),
            unretired: Mutex::default(),
            command_triggers: Default::default(),
            trigger_file: Default::default(),
            command_in_flight: Default::default(),
        }));

        // Same boot, no reboot: observation frees the stuck firing cleanly.
        assert!(!handle.observe_precheck(&host, &interrupted, 300).unwrap());
        assert!(
            !firing_dir.exists(),
            "legacy_synthetic={legacy_synthetic}: precheck directory must be discarded"
        );
        assert!(
            !project.join("obs").exists(),
            "stale Interrupted firing must never be resurrected"
        );
        {
            let mut store = registry.lock().unwrap();
            let saved = store.automation(automation.id).unwrap();
            assert_eq!(saved.active_firing, None);
            assert_eq!(saved.blocked, None);
            assert!(!saved.enabled, "enabled must remain false after recovery");
            let settled = store.automation_firing(interrupted.id).unwrap();
            assert_eq!(settled.state, FiringState::Interrupted);
            assert_eq!(settled.run, None);
            assert!(store.automation_update_blockers().unwrap().is_empty());
            assert!(
                store
                    .pending_automation_notifications(100)
                    .unwrap()
                    .is_empty(),
                "pending PrecheckInterrupted notification must be suppressed"
            );
            let latest = store
                .automation_audit(automation.id, None, 10)
                .unwrap()
                .events
                .remove(0);
            assert_eq!(latest.cause, LifecycleCause::PrecheckRecovered);
            assert_eq!(latest.firing, Some(interrupted.id));
            assert!(!latest.blocked);
            assert!(!latest.enabled);
            // The automation can now be re-enabled normally without rebooting.
            let reenabled = store
                .set_automation_enabled(
                    saved.id,
                    saved.revision,
                    Some(Occurrence {
                        due_ms: u64::MAX / 2,
                        local: "2099-01-01T00:00".into(),
                    }),
                    true,
                    350,
                )
                .unwrap();
            assert!(reenabled.enabled);
        }
        let db = rusqlite::Connection::open(&db_path).unwrap();
        let evidence: String = db
            .query_row(
                "SELECT evidence FROM automation_precheck_history_cleanup WHERE firing=?1 AND revision=?2",
                rusqlite::params![interrupted.id.to_string(), interrupted.revision],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(evidence, "not_launched");
    }
}

#[test]
fn unlaunched_precheck_claim_with_deleted_target_fails_cleanly_without_looping() {
    use crate::{
        automations::{DirectoryIdentity, Occurrence},
        host::model::Registry,
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, ProjectKind},
        workspace_model::ModelEdit,
    };
    use std::os::unix::fs::MetadataExt;

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let db_path = directory.path().join("model.sqlite3");
    let mut model = Registry::at(&db_path).unwrap();
    model
        .apply(&ModelEdit::OpenProject {
            repository: project.clone(),
            name: "Vanished target fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let meta = project.metadata().unwrap();
    let identity = DirectoryIdentity {
        device: meta.dev(),
        inode: meta.ino(),
    };
    let definition = serde_json::from_value(serde_json::json!({
        "name": "Deleted target check",
        "prompt": "Must never run",
        "agent": {
            "provider": "Claude",
            "account": null,
            "target": {"repository": project, "directory": project, "channel": null},
            "surface": "Chat",
            "model": null,
            "permission_mode": null
        },
        "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
        "session_mode": "fresh",
        "precheck": {"command": "exit 0", "timeout_seconds": 5}
    }))
    .unwrap();
    let automation = model.create_automation(definition, 100, identity).unwrap();
    let enabled = model
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(Occurrence {
                due_ms: u64::MAX / 2,
                local: "2099-01-01T00:00".into(),
            }),
            true,
            150,
        )
        .unwrap();
    let claim = model
        .claim_automation(
            enabled.id,
            enabled.execution_revision,
            None,
            Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    assert_eq!(claim.firing.state, FiringState::Prechecking);

    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("deleted-target-recovery"),
        boot_id: BootId::new("same-boot"),
        host_incarnation: HostIncarnation::new("deleted-target-recovery"),
    });
    state.install_model(model);
    let host = Arc::new(HostLock::new(state));
    let registry = agent_execution::registry(&host).unwrap();
    let handle = Handle(Arc::new(Inner {
        host: Arc::downgrade(&host),
        registry: registry.clone(),
        root: directory.path().join("prechecks"),
        wake: Wake::default(),
        workers: Mutex::default(),
        launching: Mutex::default(),
        cleanup: Mutex::new(None),
        attention: Mutex::default(),
        notifications: Mutex::default(),
        sign_in_notices: Mutex::default(),
        slots: Mutex::default(),
        unsent: Mutex::default(),
        unretired: Mutex::default(),
        command_triggers: Default::default(),
        trigger_file: Default::default(),
        command_in_flight: Default::default(),
    }));

    // Delete the target directory before restart recovery runs.
    std::fs::remove_dir(&project).unwrap();

    assert!(!handle.observe_precheck(&host, &claim.firing, 300).unwrap());
    let settled = {
        let store = registry.lock().unwrap();
        let firing = store.automation_firing(claim.firing.id).unwrap();
        assert_eq!(firing.state, FiringState::Failed);
        assert_eq!(firing.run, None);
        assert_eq!(firing.stopped_by, Some(StartProblem::Folder));
        let saved = store.automation(automation.id).unwrap();
        assert_eq!(saved.active_firing, None);
        assert_eq!(saved.blocked, None);
        assert!(!saved.enabled);
        assert!(store.active_automation_firings().unwrap().is_empty());
        assert!(store.automation_update_blockers().unwrap().is_empty());
        firing
    };
    assert!(handle.0.workers.lock().unwrap().is_empty());
    let db = rusqlite::Connection::open(&db_path).unwrap();
    let evidence: String = db
        .query_row(
            "SELECT evidence FROM automation_precheck_history_cleanup WHERE firing=?1 AND revision=?2",
            rusqlite::params![claim.firing.id.to_string(), claim.firing.revision],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(evidence, "not_launched");
    // Re-observing the settled firing is an idempotent no-op without looping.
    assert!(!handle.observe_precheck(&host, &settled, 400).unwrap());
    assert!(handle.0.workers.lock().unwrap().is_empty());
}

#[test]
fn run_shell_trigger_enforces_timeout_kills_process_group_strips_env_and_handles_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let opened = crate::host::automations::target::open(&root).unwrap();
    let identity = crate::host::automations::target::Identity::capture(&opened).unwrap();
    drop(opened);

    // 1. Continuous stdout (`yes`) must time out promptly without livelocking.
    let start = Instant::now();
    let timed_out = run_shell_trigger(&root, &identity, "yes", Duration::from_millis(150), || {
        false
    });
    assert_eq!(timed_out.unwrap_err(), TriggerFailure::TimedOut(0));
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "continuous stdout livelocked: {:?}",
        start.elapsed()
    );

    // 2. Timeout kills grandchildren in the trigger's own process group.
    let pid_file = root.join("grandchild.pid");
    let script = format!(
        "sleep 30 & echo $! > {}; wait",
        crate::process::shell_quote(&pid_file.to_string_lossy())
    );
    assert_eq!(
        run_shell_trigger(
            &root,
            &identity,
            &script,
            Duration::from_millis(200),
            || { false }
        )
        .unwrap_err(),
        TriggerFailure::TimedOut(0)
    );
    if let Ok(pid_text) = std::fs::read_to_string(&pid_file)
        && let Ok(pid) = pid_text.trim().parse::<libc::pid_t>()
    {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_ne!(
            unsafe { libc::kill(pid, 0) },
            0,
            "grandchild process {pid} survived shell trigger timeout"
        );
    }

    // 3. AUTHORITY_ENV is stripped and PWD matches the target directory.
    let env_check = format!(
        "if [ -n \"${{{}:-}}\" ]; then echo LEAKED; exit 1; fi; pwd",
        crate::agent_execution::AUTHORITY_ENV
    );
    let out = run_shell_trigger(&root, &identity, &env_check, Duration::from_secs(2), || {
        false
    })
    .expect("env check should succeed");
    assert_eq!(PathBuf::from(out.text), root);

    // A command that ended before it was stopped is still heard out.
    let asked = std::cell::Cell::new(false);
    let stopped = || {
        let before = asked.replace(true);
        if !before {
            std::thread::sleep(Duration::from_millis(300));
        }
        before
    };
    let out = run_shell_trigger(
        &root,
        &identity,
        "echo work",
        Duration::from_secs(5),
        stopped,
    );
    assert_eq!(out.unwrap().text, "work");

    // 4. A non-zero exit fails with its code; exit 0 with no stdout doesn't fail.
    assert_eq!(
        run_shell_trigger(&root, &identity, "exit 1", Duration::from_secs(2), || false)
            .unwrap_err(),
        TriggerFailure::Exited(1)
    );
    assert_eq!(
        run_shell_trigger(&root, &identity, "true", Duration::from_secs(2), || false)
            .unwrap()
            .text,
        ""
    );

    // 5. NUL bytes are stripped and multi-byte UTF-8 output is safely truncated
    // within MAX_TRIGGER_INPUT_BYTES on a valid char boundary.
    let nul_out = run_shell_trigger(
        &root,
        &identity,
        "printf 'hi\\000there'",
        Duration::from_secs(2),
        || false,
    )
    .expect("NUL command should succeed");
    assert_eq!(nul_out.text, "hithere");

    let utf8_cmd = "head -c 65534 /dev/zero | tr '\\000' 'a'; printf '€€€'";
    let truncated = run_shell_trigger(&root, &identity, utf8_cmd, Duration::from_secs(5), || false)
        .expect("UTF-8 command should succeed");
    assert!(!truncated.text.contains('\0'));
    assert!(truncated.text.starts_with("aaaa"));
    assert!(truncated.text.len() <= crate::automations::MAX_TRIGGER_INPUT_BYTES);
}

#[test]
fn run_now_rejects_permission_prompt_directly_and_paused_external_trigger() {
    let (_directory, _host, handle, automation) = manual_precheck_fixture();

    // Direct Handle::run_now on a When::PermissionPrompt automation is refused.
    let prompt_def = crate::automations::builtin::default(
        crate::automations::builtin::PERMISSION_REVIEWER,
        automation.definition.agent.target.clone(),
    )
    .unwrap();
    let prompt_auto = handle
        .0
        .registry
        .lock()
        .unwrap()
        .create_automation(prompt_def, 100, automation.target_identity.clone())
        .unwrap();
    let err = handle
        .run_now(
            prompt_auto.id,
            prompt_auto.execution_revision,
            Uuid::new_v4(),
            true,
            None,
            None,
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("asks for permission, not by hand"), "{err}");

    // External trigger against a paused bot is refused.
    let mut external_def = automation.definition.clone();
    external_def.when = crate::automations::When::External {
        label: Some("hook".into()),
    };
    external_def.precheck = None;
    let external_auto = handle
        .0
        .registry
        .lock()
        .unwrap()
        .create_automation(external_def, 100, automation.target_identity)
        .unwrap();
    let err = handle
        .run_now(
            external_auto.id,
            external_auto.execution_revision,
            Uuid::new_v4(),
            true,
            None,
            Some(crate::automations::ExternalTrigger {
                input: Some("hello".into()),
                source: Some("hook".into()),
            }),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("paused"), "{err}");
}

#[test]
fn broker_drop_cancels_and_joins_in_flight_command_trigger() {
    let (directory, host, handle, mut automation) = manual_precheck_fixture();
    let root = directory.path().canonicalize().unwrap();
    let bot_dir = root.join("bot-drop");
    std::fs::create_dir(&bot_dir).unwrap();
    let opened = crate::host::automations::target::open(&bot_dir).unwrap();
    let identity = crate::host::automations::target::Identity::capture(&opened).unwrap();
    drop(opened);

    automation.definition.agent.target.repository = bot_dir.clone();
    automation.definition.agent.target.directory = bot_dir;
    automation.definition.bot.project_agnostic = true;
    automation.definition.precheck = None;
    automation.definition.when = crate::automations::When::ShellCommand {
        command: "sleep 30".into(),
        interval_seconds: 60,
        timeout_seconds: 30,
    };
    {
        let mut reg = handle.0.registry.lock().unwrap();
        let created = reg
            .create_automation(automation.definition, 100, identity)
            .unwrap();
        reg.set_event_automation_enabled(created.id, created.revision, true, true, 120)
            .unwrap();
    }

    let _ = handle.poll_command_triggers(&host);
    assert_eq!(
        handle.0.command_in_flight.lock().unwrap().threads.len(),
        1,
        "expected one in-flight command trigger thread"
    );

    let broker = Broker {
        handle: handle.clone(),
        thread: None,
        _notices: None,
    };
    let start = Instant::now();
    drop(broker);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "Broker::drop waited too long to cancel and join command trigger: {:?}",
        start.elapsed()
    );
    let in_flight = handle.0.command_in_flight.lock().unwrap();
    assert!(in_flight.active.is_empty());
    assert!(in_flight.threads.is_empty());
}

#[test]
fn poll_command_triggers_cancels_in_flight_on_pause_and_claim_allows_saved_command_without_shown_revision()
 {
    let (directory, host, handle, mut automation) = manual_precheck_fixture();
    let root = directory.path().canonicalize().unwrap();
    let bot_dir = root.join("bot-pause");
    std::fs::create_dir(&bot_dir).unwrap();
    let opened = crate::host::automations::target::open(&bot_dir).unwrap();
    let identity = crate::host::automations::target::Identity::capture(&opened).unwrap();
    drop(opened);

    // Register a saved command and attach it to a ShellCommand bot.
    let saved_cmd = {
        let mut reg = handle.0.registry.lock().unwrap();
        reg.create_command(
            Uuid::new_v4(),
            crate::commands::Definition {
                name: "Inbox sweep".into(),
                description: String::new(),
                accepts: crate::commands::Accepts::Nothing,
                input_label: None,
                prompt: "Handle incoming items".into(),
                variants: vec![crate::commands::Variant {
                    provider: crate::agent::Provider::Claude,
                    model: None,
                    reasoning_effort: None,
                    permission_mode: Some("plan".into()),
                }],
                accounts: Default::default(),
                session: Default::default(),
            },
        )
        .unwrap()
    };
    automation.definition.agent.target.repository = bot_dir.clone();
    automation.definition.agent.target.directory = bot_dir;
    automation.definition.bot.project_agnostic = true;
    automation.definition.precheck = None;
    automation.definition.command = Some(crate::automations::CommandChoice {
        id: saved_cmd.id,
        name: saved_cmd.definition.name.clone(),
        revision: None,
        input: None,
        question: None,
    });
    automation.definition.bot.extra_triggers = vec![crate::automations::When::ShellCommand {
        command: "sleep 30".into(),
        interval_seconds: 60,
        timeout_seconds: 30,
    }];
    let enabled = {
        let mut reg = handle.0.registry.lock().unwrap();
        let created = reg
            .create_automation(automation.definition, 100, identity)
            .unwrap();
        reg.set_automation_enabled(
            created.id,
            created.revision,
            Some(crate::automations::Occurrence {
                due_ms: 9_999_999,
                local: "2099-01-01 09:00".into(),
            }),
            true,
            120,
        )
        .unwrap()
    };

    // A command trigger can claim its held output without a shown command.
    let key = (enabled.id, enabled.execution_revision, 2);
    let from = TriggerCommand {
        command: "sleep 30".into(),
        directory: enabled.definition.agent.target.directory.clone(),
    };
    let output = TriggerOutput {
        text: "new mail".into(),
        digest: blake3::hash(b"new mail"),
    };
    handle.take_up_check(&host, key, Duration::from_secs(60), from, Ok(output));
    let request = handle.0.command_triggers.lock().unwrap()[&key]
        .held
        .as_ref()
        .unwrap()
        .request;
    let (claim, launching) = handle
        .claim_manual_with(
            enabled.id,
            enabled.execution_revision,
            Started {
                trigger: Trigger::Manual { request },
                by: Some(key.2),
            },
            None,
            true,
            None,
            Some((key.2, request)),
            Some("new mail"),
            Some("Command · poll"),
            true,
            &AccountRoute::Saved,
            200,
        )
        .unwrap();
    assert!(claim.accepted.is_some());
    // A late discard cannot take something from a run which has claimed it.
    handle.discard_found(&host, enabled.id, &request.to_string());
    assert_eq!(
        handle.0.command_triggers.lock().unwrap()[&key]
            .held
            .as_ref()
            .unwrap()
            .run,
        Some(claim.firing.id)
    );
    drop(launching);

    // Spawn an in-flight trigger on a second bot, then pause it and verify its
    // cancel flag is raised on the next poll.
    let bot_dir2 = root.join("bot-cancel");
    std::fs::create_dir(&bot_dir2).unwrap();
    let opened2 = crate::host::automations::target::open(&bot_dir2).unwrap();
    let identity2 = crate::host::automations::target::Identity::capture(&opened2).unwrap();
    drop(opened2);
    let mut def2 = enabled.definition.clone();
    def2.command = None;
    def2.when = crate::automations::When::ShellCommand {
        command: "sleep 30".into(),
        interval_seconds: 60,
        timeout_seconds: 30,
    };
    def2.bot.extra_triggers.clear();
    def2.agent.target.repository = bot_dir2.clone();
    def2.agent.target.directory = bot_dir2;
    let enabled2 = {
        let mut reg = handle.0.registry.lock().unwrap();
        let created = reg.create_automation(def2, 100, identity2).unwrap();
        reg.set_event_automation_enabled(created.id, created.revision, true, true, 120)
            .unwrap()
    };
    let _ = handle.poll_command_triggers(&host);
    let cancel_flag = handle
        .0
        .command_in_flight
        .lock()
        .unwrap()
        .active
        .get(&(enabled2.id, enabled2.execution_revision, 1))
        .cloned()
        .expect("in-flight trigger flag");
    assert!(!cancel_flag.load(Ordering::Acquire));

    // Pause the bot and poll again: the in-flight trigger must be cancelled.
    handle
        .0
        .registry
        .lock()
        .unwrap()
        .set_event_automation_enabled(enabled2.id, enabled2.revision, false, false, 250)
        .unwrap();
    let _ = handle.poll_command_triggers(&host);
    assert!(cancel_flag.load(Ordering::Acquire));

    // Join the cancelled thread cleanly via Broker::drop.
    drop(Broker {
        handle,
        thread: None,
        _notices: None,
    });
}

/// A bot started by `command`, checked in a folder of its own.
fn command_bot(
    root: &Path,
    handle: &Handle,
    mut definition: crate::automations::Definition,
    command: &str,
) -> (crate::automations::Automation, PathBuf) {
    let folder = root.canonicalize().unwrap().join("bot");
    std::fs::create_dir(&folder).unwrap();
    let opened = crate::host::automations::target::open(&folder).unwrap();
    let identity = crate::host::automations::target::Identity::capture(&opened).unwrap();
    definition.agent.target.repository = folder.clone();
    definition.agent.target.directory = folder.clone();
    definition.bot.project_agnostic = true;
    definition.precheck = None;
    definition.when = crate::automations::When::ShellCommand {
        command: command.into(),
        interval_seconds: 10,
        timeout_seconds: 5,
    };
    let mut registry = handle.0.registry.lock().unwrap();
    let created = registry
        .create_automation(definition, 100, identity)
        .unwrap();
    let enabled = registry
        .set_event_automation_enabled(created.id, created.revision, true, true, 120)
        .unwrap();
    (enabled, folder)
}

/// Checks what is due, to its end.
///
/// No agent can start in these fixtures, so every run fails with nothing sent.
/// One that a command's output just started takes it up all the same.
fn poll_triggers(handle: &Handle, host: &SharedHost, bot: Uuid) {
    let before = runs_of(handle, bot).len();
    let _ = handle.poll_command_triggers(host);
    // Apart from the loop: each thread takes this lock as it ends.
    let threads = handle.0.command_in_flight.lock().unwrap().take_threads();
    for thread in threads {
        thread.join().unwrap();
    }
    let runs = runs_of(handle, bot);
    if runs.len() > before && runs[0].state == FiringState::Failed {
        for trigger in handle.0.command_triggers.lock().unwrap().values_mut() {
            trigger.taken_up(runs[0].id);
        }
    }
}

/// Checks the trigger command of `bot` once, as if it were due, and waits for
/// what comes of that. Returns how many runs the bot has had.
fn check_command(handle: &Handle, host: &SharedHost, bot: Uuid) -> usize {
    for trigger in handle.0.command_triggers.lock().unwrap().values_mut() {
        trigger.due = TriggerTime::now();
    }
    poll_triggers(handle, host, bot);
    runs_of(handle, bot).len()
}

fn runs_of(handle: &Handle, bot: Uuid) -> Vec<Firing> {
    handle
        .0
        .registry
        .lock()
        .unwrap()
        .automation_history(Some(bot), None, 50)
        .unwrap()
        .firings
}

fn end_runs(handle: &Handle, bot: Uuid) {
    for run in runs_of(handle, bot) {
        if run.state.is_active() {
            handle
                .0
                .registry
                .lock()
                .unwrap()
                .fail_automation_start(run.id, "The fixture ended it".into(), 500, None)
                .unwrap();
        }
    }
}

#[test]
fn a_trigger_command_starts_a_run_again_only_for_something_new() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, folder) = command_bot(
        directory.path(),
        &handle,
        automation.definition,
        "cat news 2>/dev/null",
    );
    let news = folder.join("news");

    std::fs::write(&news, "one").unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 1);
    end_runs(&handle, bot.id);
    assert_eq!(check_command(&handle, &host, bot.id), 1, "nothing new");
    assert_eq!(check_command(&handle, &host, bot.id), 1, "nothing new");

    std::fs::write(&news, "two").unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 2);
    end_runs(&handle, bot.id);

    // It went away and came back.
    std::fs::remove_file(&news).unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 2);
    std::fs::write(&news, "two").unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 3);

    // A trigger from outside during a run is skipped, as the form says.
    let (held, launching) = handle
        .claim_manual(
            bot.id,
            bot.execution_revision,
            Uuid::new_v4(),
            None,
            true,
            None,
            None,
            None,
            &AccountRoute::Saved,
            200,
        )
        .unwrap();
    assert!(held.firing.state.is_active());
    let skipped = handle
        .run_now(
            bot.id,
            bot.execution_revision,
            Uuid::new_v4(),
            true,
            None,
            Some(crate::automations::ExternalTrigger {
                input: None,
                source: None,
            }),
        )
        .unwrap();
    assert_eq!(skipped.state, FiringState::Skipped);
    assert_eq!(skipped.skip, Some(crate::automations::SkipReason::Overlap));
    drop(launching);
    end_runs(&handle, bot.id);

    // Output whose run was skipped is still new.
    for trigger in handle.0.command_triggers.lock().unwrap().values_mut() {
        trigger.started(skipped.id, blake3::hash(b"two"));
        // So as not to rest below.
        trigger.in_a_row = 1;
    }
    assert_eq!(check_command(&handle, &host, bot.id), 6);
    end_runs(&handle, bot.id);

    // What is new can be past what a run is told.
    let long = "a".repeat(crate::automations::MAX_TRIGGER_INPUT_BYTES);
    std::fs::write(&news, &long).unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 7);
    end_runs(&handle, bot.id);
    std::fs::write(&news, format!("{long}more")).unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 8);
}

/// Nobody opened these bots to text from outside, though they may be started.
#[test]
fn only_a_bot_with_an_external_trigger_takes_text_from_outside() {
    use crate::automations::{ExternalTrigger, When};

    let (directory, _host, handle, automation) = manual_precheck_fixture();
    let schedule = automation.definition.when.clone();
    let (mut bot, _) = command_bot(directory.path(), &handle, automation.definition, "true");
    let trigger =
        |bot: &crate::automations::Automation, input: Option<&str>, source: Option<&str>| {
            handle
                .run_now(
                    bot.id,
                    bot.execution_revision,
                    Uuid::new_v4(),
                    true,
                    None,
                    Some(ExternalTrigger {
                        input: input.map(Into::into),
                        source: source.map(Into::into),
                    }),
                )
                .map_err(|error| error.to_string())
        };
    for (input, source) in [(Some("do this"), None), (None, Some("do this"))] {
        let error = trigger(&bot, input, source).unwrap_err();
        assert!(error.contains("no external trigger"), "{error}");
    }
    assert_eq!(runs_of(&handle, bot.id).len(), 0);
    let run = trigger(&bot, None, None).unwrap();
    assert_eq!(run.trigger_source.as_deref(), Some("cagents bot trigger"));
    end_runs(&handle, bot.id);

    bot.definition.when = schedule;
    let carries = ExternalTrigger {
        input: Some("do this".into()),
        source: None,
    };
    assert!(!bot.definition.accepts_external_trigger(&carries));
    bot.definition.bot.extra_triggers = vec![When::External { label: None }];
    assert!(bot.definition.accepts_external_trigger(&carries));
}

/// Move both readings back, even on a computer just started.
fn earlier(at: &mut TriggerTime, by: Duration) {
    at.awake = at.awake.checked_sub(by).unwrap();
    at.boot = at.boot.and_then(|up| up.checked_sub(by));
}

/// Lets `time` pass since the last run of each trigger was seen to be over.
fn let_pass(handle: &Handle, time: Duration) {
    for trigger in handle.0.command_triggers.lock().unwrap().values_mut() {
        let ended = trigger.started.as_mut().unwrap().ended.as_mut().unwrap();
        earlier(ended, time);
        if let Some(since) = &mut trigger.quiet_since {
            earlier(since, time);
        }
    }
}

fn definition_of(handle: &Handle, bot: Uuid) -> crate::automations::Definition {
    let registry = handle.0.registry.lock().unwrap();
    registry.automation(bot).unwrap().definition
}

fn notes(handle: &Handle, bot: Uuid) -> Vec<String> {
    handle
        .trigger_notes(bot, &definition_of(handle, bot), true)
        .into_iter()
        .map(|note| note.said)
        .collect()
}

const UNCHANGED: &str = "Its output hasn't changed since the last run.";

/// Every run here fails to start, and what it was for is still there after it.
#[test]
fn unchanged_output_starts_a_run_again_after_a_growing_wait() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, _) = command_bot(
        directory.path(),
        &handle,
        automation.definition,
        "echo work",
    );
    assert_eq!(check_command(&handle, &host, bot.id), 1);
    assert_eq!(runs_of(&handle, bot.id)[0].state, FiringState::Failed);
    assert!(notes(&handle, bot.id).is_empty());

    let mut runs = 1;
    for minutes in [5, 10, 20, 40, 60, 60] {
        assert_eq!(check_command(&handle, &host, bot.id), runs);
        assert_eq!(notes(&handle, bot.id), [UNCHANGED]);
        let_pass(&handle, Duration::from_secs(minutes * 60 - 30));
        assert_eq!(check_command(&handle, &host, bot.id), runs, "{minutes}");
        let_pass(&handle, Duration::from_secs(30));
        runs += 1;
        assert_eq!(check_command(&handle, &host, bot.id), runs, "{minutes}");
        assert!(notes(&handle, bot.id).is_empty());
    }
}

/// The command prints nothing, so what came during a run looks like what
/// started it.
#[test]
fn what_arrives_during_a_run_gets_one_of_its_own() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, folder) = command_bot(
        directory.path(),
        &handle,
        automation.definition,
        "test -n \"$(ls inbox)\"",
    );
    let inbox = folder.join("inbox");
    std::fs::create_dir(&inbox).unwrap();
    std::fs::write(inbox.join("a"), "").unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 1);

    // That run is still going when the next item comes.
    let (held, launching) = handle
        .claim_manual(
            bot.id,
            bot.execution_revision,
            Uuid::new_v4(),
            None,
            true,
            None,
            None,
            None,
            &AccountRoute::Saved,
            200,
        )
        .unwrap();
    for trigger in handle.0.command_triggers.lock().unwrap().values_mut() {
        trigger.started.as_mut().unwrap().run = held.firing.id;
    }
    std::fs::remove_file(inbox.join("a")).unwrap();
    std::fs::write(inbox.join("b"), "").unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 2);
    drop(launching);
    end_runs(&handle, bot.id);

    assert_eq!(check_command(&handle, &host, bot.id), 2);
    assert_eq!(notes(&handle, bot.id), [UNCHANGED]);
    let_pass(&handle, UNCHANGED_WAIT);
    assert_eq!(check_command(&handle, &host, bot.id), 3);
}

#[test]
fn a_command_whose_output_always_changes_rests_after_several_runs() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, folder) = command_bot(directory.path(), &handle, automation.definition, "cat news");
    let news = folder.join("news");
    let rests = || {
        let timers = handle.0.command_triggers.lock().unwrap();
        timers
            .values()
            .next()
            .unwrap()
            .due
            .since(TriggerTime::now())
            > REST / 2
    };
    for run in 1..=RUNS_IN_A_ROW as usize {
        std::fs::write(&news, run.to_string()).unwrap();
        assert_eq!(check_command(&handle, &host, bot.id), run);
    }
    std::fs::write(&news, "more").unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 5);
    assert!(rests());
    // As if the rest were over; the next run is followed by one too.
    assert_eq!(check_command(&handle, &host, bot.id), 6);
    assert_eq!(check_command(&handle, &host, bot.id), 6);
    assert!(rests());

    assert_eq!(notes(&handle, bot.id), [RESTS]);

    // A check that finds nothing new doesn't end the row, as of a command that
    // prints the time and is checked more often than that changes.
    assert_eq!(check_command(&handle, &host, bot.id), 6);
    assert_eq!(notes(&handle, bot.id), [UNCHANGED]);
    std::fs::write(&news, "still more").unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 7);
    assert_eq!(check_command(&handle, &host, bot.id), 7);
    assert!(rests());

    // Nor does one that says there is nothing to do.
    std::fs::remove_file(&news).unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 7);
    std::fs::write(&news, "and more").unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 8);
    assert_eq!(check_command(&handle, &host, bot.id), 8);
    assert!(rests());

    // Time without a run does.
    for trigger in handle.0.command_triggers.lock().unwrap().values_mut() {
        let since = trigger.quiet_since.as_mut().unwrap();
        earlier(since, REST * 2);
    }
    for run in 9..=10 {
        std::fs::write(&news, run.to_string()).unwrap();
        assert_eq!(check_command(&handle, &host, bot.id), run);
        assert!(!rests());
    }
    assert_eq!(check_command(&handle, &host, bot.id), 10);
    assert!(rests());
}

#[test]
fn only_a_trigger_command_that_is_clearly_broken_says_so() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, folder) = command_bot(
        directory.path(),
        &handle,
        automation.definition,
        "exit $(cat code)",
    );
    for (code, said) in [
        ("1", None),
        ("3", None),
        ("126", Some("Its command can't be run (exit code 126).")),
        ("127", Some("Its command wasn't found (exit code 127).")),
        ("137", Some("Its command was ended by a signal.")),
        ("1", None),
    ] {
        std::fs::write(folder.join("code"), code).unwrap();
        for _ in 0..4 {
            assert_eq!(check_command(&handle, &host, bot.id), 0);
        }
        assert_eq!(notes(&handle, bot.id), Vec::from_iter(said), "{code}");
    }
    assert_eq!(
        TriggerFailure::TimedOut(30).fault().unwrap(),
        "Its command took longer than 30 seconds."
    );
    for failure in [
        TriggerFailure::Killed,
        TriggerFailure::Folder,
        TriggerFailure::NotRun,
    ] {
        assert!(failure.fault().is_some());
    }
}

#[test]
fn what_a_trigger_brings_goes_into_the_prompt_as_data() {
    use crate::prompt_data::{HOSTILE, TRIGGER_NOTICE, split};

    let told = |input: &str, source: &str| {
        format_external_trigger(Some(&crate::automations::ExternalTrigger {
            input: Some(input.into()),
            source: Some(source.into()),
        }))
        .0
        .unwrap()
    };
    for hostile in HOSTILE {
        let prompt = told(hostile, "Command · poll");
        let (words, values) = split(&prompt);
        assert_eq!(words, format!("{TRIGGERED}\n\n{TRIGGER_NOTICE}\n\n[data]"));
        assert_eq!(values[0]["text"], hostile.trim());
        assert_eq!(values[0]["source"], "Command · poll");
    }
    // The most a trigger brings still fits in a prompt, however it is written.
    let longest = "\u{200b}".repeat(crate::automations::MAX_TRIGGER_INPUT_BYTES / 3);
    assert!(told(&longest, "x").len() < crate::agent_execution::MAX_PROMPT_BYTES);
    assert_eq!(format_external_trigger(None), (None, None));
}

/// The command of the first trigger of `bot`.
fn command_of(bot: &crate::automations::Automation) -> TriggerCommand {
    let Some(crate::automations::When::ShellCommand { command, .. }) =
        bot.definition.all_triggers().next()
    else {
        panic!("it has no command");
    };
    TriggerCommand {
        command: command.clone(),
        directory: bot.definition.agent.target.directory.clone(),
    }
}

/// Asks again for a run for what each trigger holds, as if its wait were over.
fn ask_again(handle: &Handle, host: &SharedHost, bot: Uuid) -> usize {
    for trigger in handle.0.command_triggers.lock().unwrap().values_mut() {
        if let Some(held) = &mut trigger.held {
            held.retry = TriggerTime::now();
        }
    }
    poll_triggers(handle, host, bot);
    runs_of(handle, bot).len()
}

fn holds(handle: &Handle) -> bool {
    let timers = handle.0.command_triggers.lock().unwrap();
    timers.values().any(|trigger| trigger.held.is_some())
}

/// The command takes what it prints from where it was, so nobody finds it again.
#[test]
fn what_a_trigger_command_took_is_held_until_a_run_starts() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, folder) = command_bot(
        directory.path(),
        &handle,
        automation.definition,
        "echo checked >> checks; cat news && rm news",
    );
    let from = || command_of(&bot);
    let bring = || std::fs::write(folder.join("news"), "work").unwrap();
    let checks = || {
        let checks = std::fs::read_to_string(folder.join("checks")).unwrap();
        checks.lines().count()
    };

    // An update holds new work back.
    bring();
    let control = Arc::clone(host.control_gate());
    let exclusive = control.exclusive();
    assert_eq!(check_command(&handle, &host, bot.id), 0);
    drop(exclusive);
    assert!(holds(&handle) && !folder.join("news").exists());
    assert_eq!(ask_again(&handle, &host, bot.id), 1);
    assert!(!holds(&handle));
    assert_eq!(checks(), 1, "the command isn't run while its output waits");
    end_runs(&handle, bot.id);

    // Its run can't start.
    bring();
    let key = *handle
        .0
        .command_triggers
        .lock()
        .unwrap()
        .keys()
        .next()
        .unwrap();
    let away = folder.with_file_name("away");
    let output = TriggerOutput {
        text: "more".into(),
        digest: blake3::hash(b"more"),
    };
    let day = Duration::from_secs(24 * 60 * 60);
    handle.take_up_check(&host, key, day, from(), Ok(output));
    std::fs::rename(&folder, &away).unwrap();
    assert_eq!(ask_again(&handle, &host, bot.id), 1);
    let said = notes(&handle, bot.id);
    assert!(
        said[0].starts_with("What it found waits for a run to start. "),
        "{said:?}"
    );
    std::fs::rename(&away, &folder).unwrap();

    // Then another trigger's run comes first.
    let (_, launching) = handle
        .claim_manual(
            bot.id,
            bot.execution_revision,
            Uuid::new_v4(),
            None,
            true,
            None,
            None,
            None,
            &AccountRoute::Saved,
            200,
        )
        .unwrap();
    handle.start_held(&host, key);
    assert_eq!(ask_again(&handle, &host, bot.id), 2);
    assert!(holds(&handle));
    drop(launching);
    end_runs(&handle, bot.id);

    // And its bot is paused for a while.
    let switch = |enabled| {
        let mut registry = handle.0.registry.lock().unwrap();
        let revision = registry.automation(bot.id).unwrap().revision;
        registry
            .set_event_automation_enabled(bot.id, revision, enabled, true, 300)
            .unwrap();
    };
    switch(false);
    assert_eq!(ask_again(&handle, &host, bot.id), 2);
    assert!(holds(&handle));
    switch(true);
    assert_eq!(ask_again(&handle, &host, bot.id), 3);
    assert!(!holds(&handle) && notes(&handle, bot.id).is_empty());
    assert_eq!(checks(), 1);
    end_runs(&handle, bot.id);

    // A run that ended before anything was sent didn't take it up.
    let key = {
        let registry = handle.0.registry.lock().unwrap();
        (
            bot.id,
            registry.automation(bot.id).unwrap().execution_revision,
            1,
        )
    };
    let last = || {
        Ok(TriggerOutput {
            text: "last".into(),
            digest: blake3::hash(b"last"),
        })
    };
    handle.take_up_check(&host, key, day, from(), last());
    handle.start_held(&host, key);
    assert_eq!(runs_of(&handle, bot.id).len(), 4);
    assert_eq!(runs_of(&handle, bot.id)[0].state, FiringState::Failed);
    assert!(holds(&handle));
    assert!(notes(&handle, bot.id)[0].starts_with("What it found waits for a run to start. "));
    assert_eq!(ask_again(&handle, &host, bot.id), 5);
    assert!(!holds(&handle));
    end_runs(&handle, bot.id);

    // Nor is it lost when its bot is paused while the command runs.
    switch(false);
    let _ = handle.poll_command_triggers(&host);
    assert!(!holds(&handle));
    handle.take_up_check(&host, key, day, from(), last());
    let _ = handle.poll_command_triggers(&host);
    assert!(holds(&handle));

    // Another command, or a bot that is gone, keeps nothing.
    let mut other = from();
    other.command = "cat other".into();
    handle.take_up_check(&host, key, day, other, last());
    let _ = handle.poll_command_triggers(&host);
    let held_there = {
        let timers = handle.0.command_triggers.lock().unwrap();
        timers.contains_key(&key)
    };
    assert!(!held_there && holds(&handle));
    {
        let mut registry = handle.0.registry.lock().unwrap();
        let revision = registry.automation(bot.id).unwrap().revision;
        registry.remove_automation(bot.id, revision, 600).unwrap();
    }
    let _ = handle.poll_command_triggers(&host);
    assert!(handle.0.command_triggers.lock().unwrap().is_empty());
}

/// Whether a run has what a trigger found is told by that run, whatever became
/// of its bot since: a daemon can end between claiming it and writing that down.
#[test]
fn a_run_claimed_before_its_bot_was_paused_settles_what_the_trigger_holds() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, folder) = command_bot(
        directory.path(),
        &handle,
        automation.definition,
        "echo checked >> checks; exit 1",
    );
    let database = {
        let registry = handle.0.registry.lock().unwrap();
        rusqlite::Connection::open(registry.path()).unwrap()
    };
    let revision = || {
        let registry = handle.0.registry.lock().unwrap();
        registry.automation(bot.id).unwrap().execution_revision
    };
    let switch = |enabled| {
        let mut registry = handle.0.registry.lock().unwrap();
        let revision = registry.automation(bot.id).unwrap().revision;
        registry
            .set_event_automation_enabled(bot.id, revision, enabled, true, 300)
            .unwrap();
    };
    let request = || {
        let timers = handle.0.command_triggers.lock().unwrap();
        timers
            .values()
            .find_map(|trigger| Some(trigger.held.as_ref()?.request))
    };
    // Leaves output held whose run ended as `state`, with something sent at
    // `started`, and returns the request it was claimed with.
    let claimed = |text: &str, state: FiringState, started: Option<u64>, paused: bool| {
        let output = TriggerOutput {
            text: text.into(),
            digest: blake3::hash(text.as_bytes()),
        };
        let key = (bot.id, revision(), 1);
        handle.take_up_check(&host, key, Duration::ZERO, command_of(&bot), Ok(output));
        let request = request().unwrap();
        let (claim, launching) = handle
            .claim_manual(
                bot.id,
                revision(),
                request,
                None,
                true,
                None,
                None,
                None,
                &AccountRoute::Saved,
                200,
            )
            .unwrap();
        drop(launching);
        end_runs(&handle, bot.id);
        let changed = database
            .execute(
                "UPDATE automation_firings SET state=?2, record=json_set(record,
                   '$.state', json(?2), '$.started_ms', ?3) WHERE id=?1",
                rusqlite::params![
                    claim.firing.id.to_string(),
                    serde_json::to_string(&state).unwrap(),
                    started
                ],
            )
            .unwrap();
        assert_eq!(changed, 1);
        if state == FiringState::Interrupted {
            database
                .execute(
                    "UPDATE agent_runs SET state='interrupted', request=json_set(request, ?2,
                       json('true'), '$.prompt_unsent', json('true'))
                     WHERE id=(SELECT run_id FROM automation_firings WHERE id=?1)",
                    [
                        claim.firing.id.to_string(),
                        format!("$.prompt_{}", text.replace(' ', "_")),
                    ],
                )
                .unwrap();
        }
        if paused {
            switch(false);
            switch(true);
        }
        let _ = handle.settle_held();
        handle.carry_triggers();
        request
    };

    // An agent had it, so no other run gets it, and the command is run again.
    claimed("one", FiringState::Succeeded, Some(210), true);
    assert_eq!(request(), None);
    assert_eq!(check_command(&handle, &host, bot.id), 1);
    let checks = std::fs::read_to_string(folder.join("checks")).unwrap();
    assert_eq!(checks.lines().count(), 1);

    // The pause cancelled a run that hadn't begun, so another is asked for.
    let spent = claimed("two", FiringState::Cancelled, None, true);
    assert!(request().is_some_and(|request| request != spent));
    handle.0.command_triggers.lock().unwrap().clear();

    // So is one after a run that gave up starting its agent.
    let spent = claimed("three", FiringState::Failed, None, false);
    assert!(request().is_some_and(|request| request != spent));
    handle.0.command_triggers.lock().unwrap().clear();

    // Or after one that was cut off before anything was sent.
    let spent = claimed("unsent", FiringState::Interrupted, None, false);
    assert!(request().is_some_and(|request| request != spent));
    handle.0.command_triggers.lock().unwrap().clear();

    // One that may have been sent isn't sent twice, and the bot says so, also
    // once its command has found nothing more.
    claimed("may be sent", FiringState::Interrupted, None, false);
    assert_eq!(request(), None);
    let key = (bot.id, revision(), 1);
    let nothing = Err(TriggerFailure::Exited(1));
    handle.take_up_check(&host, key, Duration::ZERO, command_of(&bot), nothing);
    let note = handle
        .trigger_notes(bot.id, &definition_of(&handle, bot.id), true)
        .pop()
        .unwrap();
    assert_eq!(note.said, MAY_BE_LOST);
    handle.0.command_triggers.lock().unwrap().clear();

    // A person who cancelled it wanted no run.
    claimed("four", FiringState::Cancelled, None, false);
    assert_eq!(request(), None);
}

#[test]
fn what_a_trigger_holds_follows_its_place_and_can_be_discarded() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, _) = command_bot(directory.path(), &handle, automation.definition, "exit 1");
    let trigger = |command: &str| crate::automations::When::ShellCommand {
        command: command.into(),
        interval_seconds: 3600,
        timeout_seconds: 5,
    };
    let edit = |extra: Vec<crate::automations::When>| {
        let mut registry = handle.0.registry.lock().unwrap();
        let now = registry.automation(bot.id).unwrap();
        let mut definition = now.definition.clone();
        definition.bot.extra_triggers = extra;
        registry
            .edit_automation(bot.id, now.revision, definition, 400, now.target_identity)
            .unwrap()
    };
    let edited = edit(vec![trigger("exit 2"), trigger("exit 3")]);
    let from = TriggerCommand {
        command: "exit 3".into(),
        ..command_of(&bot)
    };
    let output = TriggerOutput {
        text: "work".into(),
        digest: blake3::hash(b"work"),
    };
    let key = (bot.id, edited.execution_revision, 3);
    handle.take_up_check(&host, key, Duration::from_secs(3600), from, Ok(output));

    // The trigger before it is removed.
    let edited = edit(vec![trigger("exit 3")]);
    handle.carry_triggers();
    let held = |handle: &Handle| -> Vec<_> {
        let timers = handle.0.command_triggers.lock().unwrap();
        timers
            .iter()
            .filter(|(_, trigger)| trigger.held.is_some())
            .map(|(key, _)| *key)
            .collect()
    };
    assert_eq!(held(&handle), [(bot.id, edited.execution_revision, 3)]);

    let note = handle
        .trigger_notes(bot.id, &definition_of(&handle, bot.id), false)
        .pop()
        .unwrap();
    assert_eq!((note.index, note.said.as_str()), (1, WAITS_FOR_BOT));
    // Asked for as a window asks.
    host.services().set_automations(Some(handle.clone()));
    let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let daemon_host = Arc::clone(&host);
    let daemon = std::thread::spawn(move || {
        crate::host::client::serve_fixture_user(peer, 1, daemon_host);
    });
    let mut client = crate::control::ControlClient::from_stream(stream).unwrap();
    let mut discard = |found: String| {
        let person = crate::agent_execution::Authority::default();
        client.discard_found(person, bot.id, found).unwrap();
    };
    discard("something else".into());
    assert_eq!(held(&handle).len(), 1);
    discard(note.holds.unwrap());
    assert!(held(&handle).is_empty());
    drop(client);
    daemon.join().unwrap();
    assert!(
        handle
            .trigger_notes(bot.id, &definition_of(&handle, bot.id), false)
            .is_empty()
    );
}

#[test]
fn discarding_waits_for_different_output_even_after_a_restart_or_a_failed_check() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, folder) = command_bot(directory.path(), &handle, automation.definition, "cat news");
    let key = (bot.id, bot.execution_revision, 1);
    let path = directory.path().join(trigger_file::NAME);
    *handle.0.trigger_file.lock().unwrap() = Some(TriggerFile {
        path: path.clone(),
        unread: None,
    });
    let news = folder.join("news");
    let original = "Work that the person discarded";
    std::fs::write(&news, original).unwrap();

    // No run can take up what the command found.
    let control = Arc::clone(host.control_gate());
    let exclusive = control.exclusive();
    assert_eq!(check_command(&handle, &host, bot.id), 0);
    drop(exclusive);
    let item = || {
        handle
            .trigger_notes(bot.id, &bot.definition, true)
            .pop()
            .unwrap()
            .holds
            .unwrap()
    };
    let found = item();
    let read = || {
        trigger_file::read(&path, TriggerTime::now(), service::now().unwrap())
            .unwrap()
            .0
    };
    let original_file = read();
    let copied = {
        let mut timers = handle.0.command_triggers.lock().unwrap();
        let trigger = timers.get_mut(&key).unwrap();
        // This request is spent but it still holds the same item.
        trigger.settle(
            Asked::Unsent {
                why: "Busy".into(),
                failed: false,
            },
            TriggerTime::now(),
        );
        trigger.held.clone().unwrap()
    };
    assert_ne!(copied.request.to_string(), found);
    handle.save_triggers();
    *handle.0.command_triggers.lock().unwrap() = read();
    assert_eq!(item(), found);
    handle.discard_found(&host, bot.id, &found);
    assert!(!holds(&handle));
    assert!(!std::fs::read_to_string(&path).unwrap().contains(original));

    // A retry worker that copied it before the discard still has to claim it.
    let old_claim = handle.run_now_inner(
        bot.id,
        bot.execution_revision,
        copied.request,
        true,
        None,
        Some(1),
        Some(crate::automations::ExternalTrigger {
            input: Some(copied.output.text),
            source: Some(copied.source),
        }),
    );
    assert!(
        old_claim
            .unwrap_err()
            .to_string()
            .contains("no longer holds")
    );
    assert!(runs_of(&handle, bot.id).is_empty());

    // An earlier file read and a late reply on an old revision can't revive it.
    let mut saved = read();
    trigger_file::join(&mut saved, original_file);
    assert!(saved[&key].held.is_none());
    *handle.0.command_triggers.lock().unwrap() = saved;
    let old = (bot.id, 0, 1);
    handle.take_up_check(
        &host,
        old,
        Duration::ZERO,
        command_of(&bot),
        Ok(TriggerOutput {
            text: original.into(),
            digest: blake3::hash(original.as_bytes()),
        }),
    );
    handle.carry_triggers();
    assert!(!holds(&handle));

    assert_eq!(check_command(&handle, &host, bot.id), 0);
    std::fs::remove_file(&news).unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 0);
    std::fs::write(&news, original).unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 0);
    assert!(!holds(&handle));

    std::fs::write(&news, "new work").unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 1);
    assert!(read()[&key].discarded.is_none());
    end_runs(&handle, bot.id);
    std::fs::write(&news, original).unwrap();
    assert_eq!(check_command(&handle, &host, bot.id), 2);
}

#[test]
fn a_discard_is_for_one_trigger_even_if_two_print_the_same_thing() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, _) = command_bot(
        directory.path(),
        &handle,
        automation.definition,
        "printf work",
    );
    let edit = |change: &dyn Fn(&mut crate::automations::Definition)| {
        let mut registry = handle.0.registry.lock().unwrap();
        let now = registry.automation(bot.id).unwrap();
        let mut definition = now.definition;
        change(&mut definition);
        let edited = registry
            .edit_automation(bot.id, now.revision, definition, 400, now.target_identity)
            .unwrap();
        registry
            .set_event_automation_enabled(bot.id, edited.revision, true, true, 410)
            .unwrap()
    };
    let command = |command: &str, interval| When::ShellCommand {
        command: command.into(),
        interval_seconds: interval,
        timeout_seconds: 5,
    };
    let edited =
        edit(&|bot| assert_eq!(bot.add_trigger(command("printf %s work", 10)).unwrap(), 2));
    let control = Arc::clone(host.control_gate());
    let exclusive = control.exclusive();
    assert_eq!(check_command(&handle, &host, bot.id), 0);
    let items = || {
        handle
            .trigger_notes(bot.id, &edited.definition, true)
            .into_iter()
            .map(|note| (note.index, note.holds.unwrap()))
            .collect::<Vec<_>>()
    };
    let before = items();
    assert_eq!(before.len(), 2);
    assert_ne!(before[0].1, before[1].1);
    let legacy = blake3::hash(b"work").to_hex();
    handle.discard_found(&host, bot.id, legacy.as_str());
    assert_eq!(items(), before, "an old window can't tell them apart");
    handle.discard_found(&host, bot.id, &before[0].1);
    assert_eq!(items(), before[1..]);
    handle.discard_found(&host, bot.id, legacy.as_str());
    assert!(items().is_empty());
    // A new interval doesn't change what the command prints.
    edit(&|bot| {
        bot.edit_trigger(1, command("printf work", 60)).unwrap();
    });
    assert_eq!(check_command(&handle, &host, bot.id), 0);
    assert!(items().is_empty());
    // Another command is free to bring the same text.
    let changed = edit(&|bot| {
        bot.edit_trigger(1, command("printf 'work'", 60)).unwrap();
    });
    assert_eq!(check_command(&handle, &host, bot.id), 0);
    let after = items();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].0, 0);
    handle.discard_found(&host, bot.id, &before[0].1);
    assert_eq!(items(), after, "a stale button names the earlier item");
    drop(exclusive);

    // A late file read can bring older work alongside the second
    // trigger's discard. Only the work can move to another trigger.
    let now = TriggerTime::now();
    let mut late = CommandTrigger::new(now);
    late.held = Some(Held::new(
        TriggerOutput {
            text: "other".into(),
            digest: blake3::hash(b"other"),
        },
        TriggerCommand {
            command: "printf %s work".into(),
            ..command_of(&bot)
        },
        "Command".into(),
        now,
    ));
    let second = (bot.id, changed.execution_revision, 2);
    {
        let mut timers = handle.0.command_triggers.lock().unwrap();
        trigger_file::join(&mut timers, CommandTriggers::from([(second, late)]));
        assert!(timers[&second].discarded.is_some());
    }
    let replaced = edit(&|bot| {
        assert_eq!(bot.add_trigger(command("printf %s work", 60)).unwrap(), 3);
        bot.remove_trigger(2).unwrap();
    });
    handle.carry_triggers();
    let timers = handle.0.command_triggers.lock().unwrap();
    let third = &timers[&(bot.id, replaced.execution_revision, 3)];
    assert!(third.discarded.is_none());
    assert_eq!(third.held.as_ref().unwrap().output.text, "other");
}

/// Each command is due when it was, whatever becomes of the bot's other
/// triggers, and also over a pause.
#[test]
fn changing_one_trigger_leaves_when_the_others_are_next_checked() {
    use crate::automations::When;
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, _) = command_bot(directory.path(), &handle, automation.definition, "exit 1");
    let edit = |change: &dyn Fn(&mut crate::automations::Definition)| {
        let mut registry = handle.0.registry.lock().unwrap();
        let now = registry.automation(bot.id).unwrap();
        let mut definition = now.definition;
        change(&mut definition);
        let edited = registry
            .edit_automation(bot.id, now.revision, definition, 400, now.target_identity)
            .unwrap();
        assert!(!edited.enabled);
        registry
            .set_event_automation_enabled(bot.id, edited.revision, true, true, 410)
            .unwrap();
    };
    let command = |command: &str| When::ShellCommand {
        command: command.into(),
        interval_seconds: 3600,
        timeout_seconds: 5,
    };
    edit(&|bot| assert_eq!(bot.add_trigger(command("exit 2")).unwrap(), 2));
    let _ = handle.poll_command_triggers(&host);
    // Apart from the loop: each thread takes this lock as it ends.
    let threads = handle.0.command_in_flight.lock().unwrap().take_threads();
    for thread in threads {
        thread.join().unwrap();
    }
    let dues = || -> Vec<_> {
        let revision = {
            let registry = handle.0.registry.lock().unwrap();
            registry.automation(bot.id).unwrap().execution_revision
        };
        let timers = handle.0.command_triggers.lock().unwrap();
        timers
            .iter()
            .map(|(&(id, its, trigger), timer)| {
                assert_eq!((id, its), (bot.id, revision));
                (trigger, timer.due)
            })
            .collect()
    };
    let before = dues();
    assert_eq!(before.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [1, 2]);

    edit(&|bot| {
        bot.edit_trigger(1, When::External { label: None }).unwrap();
        bot.add_trigger(When::External {
            label: Some("CI".into()),
        })
        .unwrap();
    });
    handle.carry_triggers();
    assert_eq!(dues(), before[1..]);

    // Which of its outside triggers it was, by the name it gives.
    let revision = {
        let registry = handle.0.registry.lock().unwrap();
        registry.automation(bot.id).unwrap().execution_revision
    };
    for (source, by) in [(Some("CI"), 3), (Some("else"), 1), (None, 1)] {
        let external = crate::automations::ExternalTrigger {
            input: Some("Build failed".into()),
            source: source.map(Into::into),
        };
        let request = Uuid::new_v4();
        let run = handle
            .run_now(bot.id, revision, request, true, None, Some(external))
            .unwrap();
        assert_eq!(run.trigger_id, Some(by), "{source:?}");
        end_runs(&handle, bot.id);
    }
}

#[test]
fn a_day_asleep_counts_towards_a_check_and_a_retry_without_running_the_command_twice() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    assert_eq!(handle.poll_command_triggers(&host), None);
    let (bot, folder) = command_bot(
        directory.path(),
        &handle,
        automation.definition,
        "echo checked >> checks; echo news",
    );
    let day = Duration::from_secs(24 * 60 * 60);
    let key = (bot.id, bot.execution_revision, 1);
    let due = TriggerTime::now().after(day);
    handle
        .0
        .command_triggers
        .lock()
        .unwrap()
        .insert(key, CommandTrigger::new(due));
    assert_eq!(handle.poll_command_triggers(&host), Some(RECHECK_CLOCK));
    assert!(!folder.join("checks").exists());

    // The boot clock has passed the deadline but the awake clock hasn't.
    let overdue = TriggerTime {
        boot: Some(Duration::ZERO),
        ..due
    };
    handle
        .0
        .command_triggers
        .lock()
        .unwrap()
        .get_mut(&key)
        .unwrap()
        .due = overdue;
    let control = Arc::clone(host.control_gate());
    let exclusive = control.exclusive();
    poll_triggers(&handle, &host, bot.id);
    drop(exclusive);
    assert!(holds(&handle));
    assert!(runs_of(&handle, bot.id).is_empty());
    {
        let mut timers = handle.0.command_triggers.lock().unwrap();
        let held = timers.get_mut(&key).unwrap().held.as_mut().unwrap();
        assert_eq!(held.refusals, 1);
        held.retry = overdue;
    }
    poll_triggers(&handle, &host, bot.id);
    assert_eq!(runs_of(&handle, bot.id).len(), 1);
    assert_eq!(
        std::fs::read_to_string(folder.join("checks")).unwrap(),
        "checked\n"
    );
}

#[test]
fn saving_a_trigger_counts_a_sleep_once_even_if_the_daemon_just_woke_up() {
    let hour = Duration::from_secs(3600);
    let now = TriggerTime {
        boot: Some(hour),
        awake: Instant::now(),
    };
    let due = now.after(hour * 24);
    let key = (Uuid::new_v4(), 1, 1);
    let commands = CommandTriggers::from([(key, CommandTrigger::new(due))]);
    // Awake time stands still through a 23-hour sleep.
    let woke = TriggerTime {
        boot: Some(hour * 24),
        ..now
    };
    let bytes = trigger_file::encode(&commands, woke, 100_000_000).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved["triggers"][0]["wait_ms"], 3_600_000);
    // Without a boot reading on either end, there is still an ordinary timer.
    assert_eq!(due.since(TriggerTime { boot: None, ..woke }), hour * 24);
    assert_eq!(TriggerTime { boot: None, ..due }.since(woke), hour * 24);
}

#[test]
fn a_daemon_that_restarts_goes_on_from_the_last_check_of_each_trigger() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, folder) = command_bot(
        directory.path(),
        &handle,
        automation.definition,
        "echo checked >> checks; exit 1",
    );
    let from = || command_of(&bot);
    let path = directory.path().join(trigger_file::NAME);
    *handle.0.trigger_file.lock().unwrap() = Some(TriggerFile {
        path: path.clone(),
        unread: None,
    });
    let restart = |later: u64| {
        let now = service::now().unwrap() + later;
        *handle.0.command_triggers.lock().unwrap() =
            trigger_file::read(&path, TriggerTime::now(), now)
                .unwrap()
                .0;
        poll_triggers(&handle, &host, bot.id);
        handle.save_triggers();
        let checks = std::fs::read_to_string(folder.join("checks")).unwrap();
        checks.lines().count()
    };
    assert_eq!(check_command(&handle, &host, bot.id), 0);
    assert!(!path.exists(), "one checked this often isn't written down");

    let hour = Duration::from_secs(60 * 60);
    let key = (bot.id, bot.execution_revision, 1);
    let nothing = Err(TriggerFailure::Exited(1));
    handle.take_up_check(&host, key, hour * 24, from(), nothing);
    let hours = |hours: u64| hours * 60 * 60 * 1000;
    assert_eq!(restart(0), 1);
    assert_eq!(restart(hours(23)), 1);
    let due = handle.0.command_triggers.lock().unwrap()[&key].due;
    let left = due.since(TriggerTime::now());
    assert!(left <= hour && left > hour / 2, "{left:?}");
    assert_eq!(restart(hours(24)), 2);

    // So is one that was under way when the daemon ended without a word.
    let checking = |checking| {
        let mut timers = handle.0.command_triggers.lock().unwrap();
        timers.get_mut(&key).unwrap().checking = checking;
    };
    checking(true);
    handle.save_triggers();
    checking(false);
    let read = trigger_file::read(&path, TriggerTime::now(), service::now().unwrap())
        .unwrap()
        .0;
    assert!(read[&key].due.since(TriggerTime::now()).is_zero());

    // A check that the daemon's end cut short is made again.
    handle.take_up_check(&host, key, hour * 24, from(), Err(TriggerFailure::Stopped));
    assert_eq!(restart(0), 3);

    // What no run took up is still there, as the same request.
    let output = TriggerOutput {
        text: "work".into(),
        digest: blake3::hash(b"work"),
    };
    handle.take_up_check(&host, key, hour * 24, from(), Ok(output));
    let request = |handle: &Handle| {
        let timers = handle.0.command_triggers.lock().unwrap();
        timers[&key].held.as_ref().map(|held| held.request)
    };
    let before = request(&handle).unwrap();
    let read = trigger_file::read(&path, TriggerTime::now(), 0).unwrap().0;
    assert_eq!(read[&key].held.as_ref().unwrap().request, before);
    assert_eq!(restart(0), 3);
    assert_eq!(runs_of(&handle, bot.id).len(), 1);
    assert_eq!(restart(0), 3);
    assert_eq!(runs_of(&handle, bot.id).len(), 1);

    // One that can't be read costs no other bot what it holds.
    let output = TriggerOutput {
        text: "more".into(),
        digest: blake3::hash(b"more"),
    };
    handle.take_up_check(&host, key, hour * 24, from(), Ok(output));
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut other = saved["triggers"][0].clone();
    other["bot"] = serde_json::json!(Uuid::new_v4());
    other["held"]["digest"] = "no digest".into();
    saved["triggers"].as_array_mut().unwrap().insert(0, other);
    let broken = serde_json::to_vec(&saved).unwrap();
    std::fs::write(&path, &broken).unwrap();
    let read = trigger_file::read_or_set_aside(&path, TriggerTime::now(), 1).unwrap();
    assert!(read.len() == 1 && read[&key].held.is_some());
    let aside = |at| std::fs::read(trigger_file::set_aside(&path, at)).unwrap();
    assert_eq!(aside(1), broken);

    // Another one leaves the first.
    crate::secure_file::replace_private_file(&path, b"{").unwrap();
    let read = trigger_file::read_or_set_aside(&path, TriggerTime::now(), 2).unwrap();
    assert!(read.is_empty() && !path.exists());
    assert_eq!((aside(1), aside(2)), (broken, b"{".to_vec()));
}

#[test]
fn a_trigger_file_that_cannot_be_read_yet_is_not_written_over() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, _) = command_bot(directory.path(), &handle, automation.definition, "exit 1");
    let key = (bot.id, bot.execution_revision, 1);
    let path = directory.path().join(trigger_file::NAME);
    let hour = Duration::from_secs(60 * 60);
    let hold = |text: &str| {
        let output = TriggerOutput {
            text: text.into(),
            digest: blake3::hash(text.as_bytes()),
        };
        handle.take_up_check(&host, key, hour, command_of(&bot), Ok(output));
    };
    *handle.0.trigger_file.lock().unwrap() = Some(TriggerFile {
        path: path.clone(),
        unread: None,
    });
    hold("kept");
    let kept = std::fs::read(&path).unwrap();

    // Something else is in its place, so reading it fails.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let (file, read) = TriggerFile::open(path.clone(), TriggerTime::now(), 0);
    assert!(file.unread.is_some() && read.is_empty());
    *handle.0.trigger_file.lock().unwrap() = Some(file);
    *handle.0.command_triggers.lock().unwrap() = read;
    hold("new");
    assert!(path.is_dir(), "it was left as it is");

    std::fs::remove_dir(&path).unwrap();
    crate::secure_file::replace_private_file(&path, &kept).unwrap();
    handle.read_triggers_again();
    let texts = |triggers: &CommandTriggers| -> BTreeSet<String> {
        triggers
            .values()
            .filter_map(|trigger| Some(trigger.held.as_ref()?.output.text.clone()))
            .collect()
    };
    let both = BTreeSet::from(["kept".to_owned(), "new".to_owned()]);
    assert_eq!(texts(&handle.0.command_triggers.lock().unwrap()), both);
    let read = trigger_file::read(&path, TriggerTime::now(), 0).unwrap().0;
    assert_eq!(texts(&read), both);
}

/// Otherwise nothing found from then on would outlast the daemon.
#[test]
fn a_trigger_file_that_never_can_be_read_is_set_aside_after_a_while() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let (bot, _) = command_bot(directory.path(), &handle, automation.definition, "exit 1");
    let path = directory.path().join(trigger_file::NAME);
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("inside"), "a person's").unwrap();
    let (mut file, _) = TriggerFile::open(path.clone(), TriggerTime::now(), 0);
    let give_up = file.unread.unwrap();
    assert!(give_up > Instant::now() + trigger_file::KEEP_TRYING / 2);
    file.unread = Some(Instant::now());
    *handle.0.trigger_file.lock().unwrap() = Some(file);

    let output = TriggerOutput {
        text: "new".into(),
        digest: blake3::hash(b"new"),
    };
    let key = (bot.id, bot.execution_revision, 1);
    let hour = Duration::from_secs(60 * 60);
    handle.take_up_check(&host, key, hour, command_of(&bot), Ok(output));
    let read = trigger_file::read(&path, TriggerTime::now(), 0).unwrap().0;
    assert_eq!(read[&key].held.as_ref().unwrap().output.text, "new");
    let aside = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().path().join("inside"))
        .find(|inside| inside.exists())
        .expect("what was in its place is kept");
    assert_eq!(std::fs::read_to_string(aside).unwrap(), "a person's");
}

#[test]
fn a_due_automation_that_cannot_start_leaves_trigger_commands_their_check() {
    let (directory, host, handle, automation) = manual_precheck_fixture();
    let now = service::now().unwrap();
    let mut definition = automation.definition.clone();
    let due = overdue_daily_schedule(&mut definition, now);
    let database = {
        let mut registry = handle.0.registry.lock().unwrap();
        let broken = registry
            .create_automation(definition, now, automation.target_identity)
            .unwrap();
        registry
            .set_automation_enabled(broken.id, broken.revision, Some(due), true, now)
            .unwrap();
        let database = rusqlite::Connection::open(registry.path()).unwrap();
        database.pragma_update(None, "foreign_keys", false).unwrap();
        database
            .execute(
                "DELETE FROM automation_revisions WHERE automation=?1",
                [broken.id.to_string()],
            )
            .unwrap();
        database
    };
    let (bot, _) = command_bot(
        directory.path(),
        &handle,
        automation.definition,
        "echo work",
    );
    handle.tick(&host).unwrap_err();
    let threads = handle.0.command_in_flight.lock().unwrap().take_threads();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(runs_of(&handle, bot.id).len(), 1);
    drop(database);
}
