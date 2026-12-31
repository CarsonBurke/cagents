use super::*;
use crate::{
    agent::Provider,
    agent_execution::{Destination, Origin, Spec, Submit, Surface, Target},
    host::chat::capacity::Holder,
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, ProjectKind, TerminalId},
    workspace_model::ModelEdit,
};

pub(in crate::host) fn host() -> SharedHost {
    Arc::new(super::super::state::HostLock::new(
        super::super::state::HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("worktree-removal"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("fixture"),
        }),
    ))
}

/// A root holding `worktree/child` and a sibling `other`.
fn tree() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("worktree/child")).unwrap();
    std::fs::create_dir(root.path().join("other")).unwrap();
    let worktree = root.path().join("worktree").canonicalize().unwrap();
    (root, worktree)
}

#[test]
fn launches_inside_a_reserved_worktree_are_refused_until_it_is_released() {
    let (root, worktree) = tree();
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&worktree, &alias).unwrap();
    let host = host();
    let reservation = Reservation::install(&host, &alias).unwrap();
    assert_eq!(reservation.path(), worktree);
    for inside in [
        worktree.clone(),
        worktree.join("child"),
        worktree.join("not/yet/created"),
        alias.join("child"),
    ] {
        let error = ensure_outside(&host, &inside).unwrap_err();
        assert_eq!(error.message, STARTING_INSIDE, "{}", inside.display());
        assert!(error.retryable, "{}", inside.display());
    }
    ensure_outside(&host, &root.path().join("other")).unwrap();
    ensure_outside(&host, root.path()).unwrap();
    assert!(
        !ensure_outside(&host, Path::new("relative"))
            .unwrap_err()
            .retryable
    );
    drop(reservation);
    ensure_outside(&host, &worktree.join("child")).unwrap();
    ensure_outside(&host, Path::new("relative")).unwrap();
}

#[test]
fn a_moved_worktree_still_refuses_launches_by_inode() {
    let (root, worktree) = tree();
    let host = host();
    let reservation = Reservation::install(&host, &worktree).unwrap();
    let pinned = open_directory(&worktree.join("child"), 0).unwrap();
    let moved = root.path().join("moved");
    std::fs::rename(&worktree, &moved).unwrap();
    assert!(
        ensure_outside_directory(&host, &pinned)
            .unwrap_err()
            .retryable
    );
    assert!(
        ensure_outside(&host, &moved.join("child"))
            .unwrap_err()
            .retryable
    );
    let unrelated = open_directory(&root.path().join("other"), 0).unwrap();
    ensure_outside_directory(&host, &unrelated).unwrap();
    drop(reservation);
    ensure_outside_directory(&host, &pinned).unwrap();
    ensure_outside(&host, &moved.join("child")).unwrap();
}

#[test]
fn removals_nested_in_or_around_a_reserved_worktree_are_refused() {
    let (root, worktree) = tree();
    let host = host();
    let _reservation = Reservation::install(&host, &worktree).unwrap();
    for overlapping in [worktree.clone(), worktree.join("child"), root.path().into()] {
        let error = Reservation::install(&host, &overlapping)
            .err()
            .expect("an overlapping removal is refused");
        assert!(error.message.contains("already being removed"));
    }
    Reservation::install(&host, &root.path().join("other")).unwrap();
}

#[test]
fn installation_waits_for_launches_already_admitted() {
    let (_root, worktree) = tree();
    let host = host();
    let gate = host.lock().unwrap().control_gate.clone();
    let admitted = gate.shared();
    assert!(Reservation::install_within(&host, &worktree, std::time::Duration::ZERO).is_err());
    // Installation waits while the request already admitted finishes.
    std::thread::scope(|scope| {
        let installing = scope.spawn(|| Reservation::install(&host, &worktree).map(drop));
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(admitted);
        installing.join().unwrap().unwrap();
    });
}

#[cfg(target_os = "linux")] // Exercises the live procfs cwd and descriptor census.
#[test]
fn the_process_scan_finds_working_directories_and_open_files() {
    let (root, worktree) = tree();
    let scan = || occupant(Path::new("/proc"), &worktree, &[std::process::id()]).unwrap();
    assert_eq!(scan(), None);
    let mut resident = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(worktree.join("child"))
        .spawn()
        .unwrap();
    assert_eq!(scan(), Some((resident.id(), "sleep".into())));
    resident.kill().unwrap();
    resident.wait().unwrap();
    assert_eq!(scan(), None);
    std::fs::write(worktree.join("child/notes"), "draft").unwrap();
    let mut writer = std::process::Command::new("sh")
        .args(["-c", "exec 3<child/notes; cd ../other; exec sleep 30"])
        .current_dir(&worktree)
        .spawn()
        .unwrap();
    // The shell moves out of the worktree before exec, keeping the file open.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::fs::read_link(format!("/proc/{}/cwd", writer.id())).ok()
        != Some(root.path().join("other").canonicalize().unwrap())
    {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(scan().map(|(pid, _)| pid), Some(writer.id()));
    writer.kill().unwrap();
    writer.wait().unwrap();
    assert_eq!(scan(), None);
}

#[cfg(target_os = "macos")]
#[test]
fn removal_refuses_when_mapped_file_occupancy_cannot_be_checked() {
    let (_root, worktree) = tree();
    let host = host();
    let reservation = Reservation::install(&host, &worktree).unwrap();
    let error = reservation.ensure_no_processes().unwrap_err();
    assert!(error.contains("process mappings"), "{error}");
    assert!(worktree.is_dir());
}

/// Closing the worktree's own sessions ends what they run there. An editor,
/// or an agent opened in another checkout, keeps running.
#[test]
fn only_the_worktrees_own_sessions_take_their_processes_with_them() {
    use std::os::unix::fs::symlink;
    let (root, worktree) = tree();
    let proc = root.path().join("proc");
    let programs = Path::new("/usr/bin");
    let other = root.path().join("other");
    for (pid, parent, name, program, directory) in [
        (1, 0, "init", programs.join("init"), &other),
        (10, 1, "cagentsd", programs.join("cagentsd"), &other),
        (11, 10, "sh) S 1 (", programs.join("sh"), &worktree),
        // A session host an earlier daemon started.
        (20, 1, "worker", programs.join("cagentsd (deleted)"), &other),
        (21, 20, "zsh", programs.join("zsh"), &worktree),
        (22, 21, "vim", programs.join("vim"), &worktree),
        // An agent opened elsewhere that runs a command here.
        (23, 20, "claude", programs.join("claude"), &other),
        (24, 23, "cargo", programs.join("cargo"), &worktree),
        (30, 1, "code", programs.join("code"), &worktree),
        (31, 30, "node", programs.join("node"), &worktree),
        // A daemon under test, built and running in the worktree.
        (40, 1, "cagentsd", worktree.join("target/cagentsd"), &other),
        (41, 40, "sh", programs.join("sh"), &worktree),
    ] {
        let process = proc.join(pid.to_string());
        std::fs::create_dir_all(&process).unwrap();
        std::fs::write(
            process.join("stat"),
            format!("{pid} ({name}) S {parent} 0 0\n"),
        )
        .unwrap();
        symlink(program, process.join("exe")).unwrap();
        symlink(directory, process.join("cwd")).unwrap();
    }
    // Linux cuts a name to 15 bytes, here inside a character.
    std::fs::write(proc.join("22/stat"), b"22 (long-editor-na\xd0) S 21 0 0\n").unwrap();
    let mut closing = closing_processes(&proc, 10, &worktree).unwrap();
    closing.sort_unstable();
    assert_eq!(closing, [10, 11, 20, 21, 22]);
}

#[test]
fn the_process_scan_finds_mapped_files_after_the_descriptor_closes() {
    use std::os::unix::fs::symlink;

    let (root, worktree) = tree();
    let proc = root.path().join("proc");
    let process = proc.join("7");
    std::fs::create_dir_all(process.join("fd")).unwrap();
    std::fs::create_dir(process.join("map_files")).unwrap();
    std::fs::write(process.join("comm"), "mapped-writer\n").unwrap();
    for link in ["cwd", "root", "exe"] {
        symlink(root.path().join("other"), process.join(link)).unwrap();
    }
    let mapping = process.join("map_files/1000-2000");
    symlink(root.path().join("other/notes"), &mapping).unwrap();
    assert_eq!(occupant(&proc, &worktree, &[0]).unwrap(), None);

    // Linux keeps this link after mmap's originating descriptor is closed.
    let file = worktree.join("child/notes");
    std::fs::write(&file, "mapped draft").unwrap();
    std::fs::remove_file(&mapping).unwrap();
    symlink(&file, &mapping).unwrap();
    assert!(
        std::fs::read_dir(process.join("fd"))
            .unwrap()
            .next()
            .is_none()
    );
    let expected = Some((7, "mapped-writer".into()));
    assert_eq!(occupant(&proc, &worktree, &[0]).unwrap(), expected);
    assert_eq!(occupant(&proc, &worktree, &[7]).unwrap(), None);

    std::fs::remove_file(&file).unwrap();
    std::fs::remove_file(&mapping).unwrap();
    let mut deleted = file.into_os_string();
    deleted.push(" (deleted)");
    symlink(deleted, &mapping).unwrap();
    assert_eq!(occupant(&proc, &worktree, &[0]).unwrap(), expected);
    std::fs::remove_file(mapping).unwrap();
    assert_eq!(occupant(&proc, &worktree, &[0]).unwrap(), None);
}

#[test]
fn hosted_and_durable_work_inside_the_worktree_refuses_its_removal() {
    let (root, worktree) = tree();
    let host = host();
    let mut registry =
        super::super::model::Registry::at(&root.path().join("registry.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: root.path().into(),
            name: "Removal fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let registry = Arc::new(crate::host::model::RegistryMutex::new("registry", registry));
    host.services()
        .set_execution_registry(Some(Arc::clone(&registry)));
    let reservation = Reservation::install(&host, &worktree).unwrap();
    reservation.ensure_unoccupied(&host).unwrap();

    let id = TerminalId::new();
    let session = crate::chat::fresh_session(
        Provider::Claude,
        id,
        worktree.join("child"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    // A page being opened to read uses the worktree as much as a start does.
    for holder in [Holder::Owner, Holder::Reader] {
        host.lock()
            .unwrap()
            .chat_spawning
            .hold(id, session.clone(), holder);
        let error = reservation.ensure_unoccupied(&host).unwrap_err();
        assert!(error.starts_with("A starting chat"), "{holder:?}: {error}");
        host.lock().unwrap().chat_spawning.remove(&id);
    }

    let submit = |directory: PathBuf, key: &str| {
        registry
            .lock()
            .unwrap()
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: root.path().into(),
                            directory,
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "Accepted work".into(),
                    idempotency_key: key.into(),
                },
                1,
            )
            .unwrap()
    };
    submit(root.path().join("other"), "elsewhere");
    reservation.ensure_unoccupied(&host).unwrap();
    submit(worktree.join("child"), "inside");
    let error = reservation.ensure_unoccupied(&host).unwrap_err();
    assert!(error.starts_with("Agent work"), "{error}");
}

#[test]
fn an_agent_observation_in_the_worktree_is_waited_for_and_refuses_its_removal_if_it_stays() {
    let (root, worktree) = tree();
    let host = host();
    host.services()
        .set_execution_registry(Some(Arc::new(crate::host::model::RegistryMutex::new(
            "registry",
            super::super::model::Registry::at(&root.path().join("registry.sqlite3")).unwrap(),
        ))));
    let probes = Arc::clone(host.agent_probes());
    let probe = |directory: PathBuf| super::super::activity::Probe {
        working_directory: directory,
        environment: BTreeMap::new(),
        unset: BTreeSet::new(),
    };
    // One elsewhere is neither waited for nor an occupant.
    let _elsewhere = probes.admit(probe(root.path().join("other")));
    let brief = probes.admit(probe(worktree.join("child")));
    let reservation = Reservation::install(&host, &worktree).unwrap();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(brief);
    });
    reservation.ensure_unoccupied(&host).unwrap();
    releaser.join().unwrap();

    let stuck = probes.admit(probe(worktree.clone()));
    let error = reservation.ensure_unoccupied(&host).unwrap_err();
    assert!(error.contains("still checking an agent"), "{error}");
    drop(stuck);
    reservation.ensure_unoccupied(&host).unwrap();
}

#[test]
fn reservation_checks_do_not_block_on_host_mutex() {
    let (_root, worktree) = tree();
    let host = host();
    let _guard = host.lock().unwrap();
    let check_host = Arc::clone(&host);
    let check_path = worktree.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        ensure_outside(&check_host, &check_path).unwrap();
        admit(&check_host, &crate::terminal_ipc::ClientRequest::Shutdown).unwrap();
        super::super::account_lifecycle::ensure_idle(&check_host).unwrap();
        super::super::account_lifecycle::ensure_paths(&check_host, [check_path]).unwrap();
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("account_lifecycle and worktree_removal checks must not serialize on HostMutex");
    worker.join().unwrap();
}

/// A process that came and went after the content was read may have written
/// what no snapshot holds.
#[test]
fn content_is_read_again_after_a_passing_process() {
    use std::{cell::Cell, time::Duration};
    const GRACE: Duration = Duration::from_secs(5);
    let using = || Err("using this worktree".to_owned());

    let (reads, passing, wrote) = (Cell::new(0), Cell::new(false), Cell::new(false));
    let result = read_undisturbed(
        |grace| {
            if grace.is_zero() && !wrote.get() {
                passing.set(true);
                return using();
            }
            // Given time, it writes its file and leaves.
            wrote.set(wrote.get() || passing.replace(false));
            Ok(())
        },
        GRACE,
        || {
            reads.set(reads.get() + 1);
            if wrote.get() {
                Err("changed".into())
            } else {
                Ok(())
            }
        },
    );
    assert_eq!((result, reads.get()), (Err("changed".into()), 2));

    let reads = Cell::new(0);
    let read = || {
        reads.set(reads.get() + 1);
        Ok(())
    };
    let result = read_undisturbed(
        |grace| if grace.is_zero() { using() } else { Ok(()) },
        GRACE,
        read,
    );
    assert_eq!((result, reads.get()), (using(), READ_ATTEMPTS));
}

/// Between Git's two steps a restored worktree lacks its unsaved work.
#[test]
fn a_shutdown_waits_for_a_restore() {
    let host = host();
    let shutdown = crate::terminal_ipc::ClientRequest::Shutdown;
    let restoring = host.worktree_restores().begin();
    let another = host.worktree_restores().begin();
    drop(another);
    assert!(admit(&host, &shutdown).is_err());
    drop(restoring);
    assert!(admit(&host, &shutdown).is_ok());
}

#[test]
fn a_refused_shutdown_stops_removals_nobody_asked_for() {
    let (_root, worktree) = tree();
    let host = host();
    let shutdown = || admit(&host, &crate::terminal_ipc::ClientRequest::Shutdown);
    let round = host.unattended_removals().clone();
    shutdown().unwrap();
    assert!(!round.is_cancelled());
    let reservation = Reservation::install(&host, &worktree).unwrap();
    assert!(shutdown().is_err());
    assert!(round.is_cancelled());
    drop(reservation);
    shutdown().unwrap();
}

#[test]
fn worktree_refusal_names_blocking_chat_agent_and_close_command() {
    let (root, worktree) = tree();
    let host = host();
    let mut registry =
        super::super::model::Registry::at(&root.path().join("registry.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: root.path().into(),
            name: "Removal fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: Some("metrics".into()),
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: root.path().into(),
                        directory: worktree.clone(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Export metrics".into(),
                idempotency_key: "metrics-chat".into(),
            },
            1,
        )
        .unwrap();
    let chat_id = TerminalId::new();
    let session = crate::chat::fresh_session(
        Provider::Claude,
        chat_id,
        worktree.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    registry
        .bind_agent(
            accepted.agent.id,
            None,
            HostedSession::Chat(session.clone()),
        )
        .unwrap();
    let registry = Arc::new(crate::host::model::RegistryMutex::new("registry", registry));
    host.services()
        .set_execution_registry(Some(Arc::clone(&registry)));

    let handle = crate::chat::runtime::Handle::fixture_waiting_remote();
    let stream = super::super::chat::presentation::ChatStream::shared(
        handle,
        uuid::Uuid::new_v4(),
        &session,
        Default::default(),
        Default::default(),
    );
    host.lock().unwrap().chats.insert(
        chat_id,
        super::super::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream,
        },
    );

    let reservation = Reservation::install(&host, &worktree).unwrap();
    let chat_prefix = short_prefix(chat_id);
    let agent_prefix = short_prefix(accepted.agent.id);

    // The owner (`RemovalCaller::User`) gets a close command for their own agent.
    let error = reservation
        .ensure_unoccupied_for(&host, RemovalCaller::User)
        .unwrap_err();
    assert_eq!(
        error,
        format!(
            "A chat is running in this worktree ({chat_prefix}, metrics). \
             Close it with `cagents agent close {agent_prefix}`, then try again."
        ),
        "live chat and its durable agent record must be deduplicated into one named refusal"
    );

    // Another session asking must NOT be told to close the person's agent.
    let other_session = RemovalCaller::Session(Lineage(TerminalId::new()));
    let error = reservation
        .ensure_unoccupied_for(&host, other_session)
        .unwrap_err();
    assert_eq!(
        error,
        format!(
            "The person's agent is running in this worktree ({chat_prefix}, metrics). \
             Ask the person before removing this worktree, then try again."
        )
    );
    assert!(!error.contains("Close it"), "{error}");
    assert!(!error.contains("agent close"), "{error}");

    // The session itself asking must NOT be told to close itself.
    let self_caller = RemovalCaller::Session(Lineage(chat_id));
    let error = reservation
        .ensure_unoccupied_for(&host, self_caller)
        .unwrap_err();
    assert_eq!(
        error,
        format!(
            "Your own session is running in this worktree ({chat_prefix}, metrics). \
             Finish here and remove this worktree from outside, then try again."
        )
    );
    assert!(!error.contains("Close it"), "{error}");
    assert!(!error.contains("agent close"), "{error}");

    // Unknown caller (unattended check) must NOT emit a close command either.
    let error = reservation.ensure_unoccupied(&host).unwrap_err();
    assert!(!error.contains("Close it"), "{error}");
    assert!(!error.contains("agent close"), "{error}");
}

#[test]
fn worktree_refusal_never_tells_caller_to_close_persons_chat_or_other_agents() {
    let (root, worktree) = tree();
    let host = host();
    let mut registry =
        super::super::model::Registry::at(&root.path().join("registry.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: root.path().into(),
            name: "Removal fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();

    // A plain chat the person opened (no Agent record).
    let person_chat_id = TerminalId::new();
    let person_session = crate::chat::fresh_session(
        Provider::Claude,
        person_chat_id,
        worktree.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let registry = Arc::new(crate::host::model::RegistryMutex::new("registry", registry));
    host.services()
        .set_execution_registry(Some(Arc::clone(&registry)));

    let handle = crate::chat::runtime::Handle::fixture_waiting_remote();
    let stream = super::super::chat::presentation::ChatStream::shared(
        handle,
        uuid::Uuid::new_v4(),
        &person_session,
        Default::default(),
        Default::default(),
    );
    host.lock().unwrap().chats.insert(
        person_chat_id,
        super::super::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream,
        },
    );

    let reservation = Reservation::install(&host, &worktree).unwrap();
    let chat_prefix = short_prefix(person_chat_id);
    for caller in [
        RemovalCaller::User,
        RemovalCaller::Session(Lineage(TerminalId::new())),
        RemovalCaller::Unknown,
    ] {
        let error = reservation
            .ensure_unoccupied_for(&host, caller)
            .unwrap_err();
        assert_eq!(
            error,
            format!(
                "The person's chat is running in this worktree ({chat_prefix}). \
                 Ask the person before removing this worktree, then try again."
            )
        );
        assert!(!error.contains("Close it"), "{error}");
        assert!(!error.contains("agent close"), "{error}");
    }

    // Replace with a child agent owned by `owner_lineage`: ONLY `owner_lineage`
    // gets a close command; another session and `User` are told whose it is.
    host.lock().unwrap().chats.clear();
    let owner_lineage = Lineage(TerminalId::new());
    let child_accepted = registry
        .lock()
        .unwrap()
        .submit_agent(
            &Origin::Child {
                parent: owner_lineage,
            },
            &Submit {
                name: Some("worker".into()),
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: root.path().into(),
                        directory: worktree.clone(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Do work".into(),
                idempotency_key: "child-worker".into(),
            },
            1,
        )
        .unwrap();
    let child_prefix = short_prefix(child_accepted.agent.id);
    let owner_prefix = short_prefix(owner_lineage);

    let owned_err = reservation
        .ensure_unoccupied_for(&host, RemovalCaller::Session(owner_lineage))
        .unwrap_err();
    assert_eq!(
        owned_err,
        format!(
            "Agent work is running in this worktree ({child_prefix}, worker). \
             Close it with `cagents agent close {child_prefix}`, then try again."
        )
    );

    let other_err = reservation
        .ensure_unoccupied_for(&host, RemovalCaller::Session(Lineage(TerminalId::new())))
        .unwrap_err();
    assert_eq!(
        other_err,
        format!(
            "Another session's agent is running in this worktree ({child_prefix}, worker). \
             It belongs to session {owner_prefix}; ask them before removing this worktree, then try again."
        )
    );
    assert!(!other_err.contains("agent close"), "{other_err}");

    let user_err = reservation
        .ensure_unoccupied_for(&host, RemovalCaller::User)
        .unwrap_err();
    assert_eq!(
        user_err,
        format!(
            "Another session's agent is running in this worktree ({child_prefix}, worker). \
             It belongs to session {owner_prefix}; ask them before removing this worktree, then try again."
        )
    );
    assert!(!user_err.contains("agent close"), "{user_err}");
}

#[test]
fn clean_label_strips_bidi_zero_width_and_escape_characters() {
    assert_eq!(
        clean_label("\u{202e}evil\u{200b}title\u{2066}\u{200d}\u{feff}\u{061c}\u{00ad}"),
        Some("eviltitle".into())
    );
    assert_eq!(
        clean_label("\u{202e}\u{200b}\u{2066}\n\x1b[31mReal\t\u{200c}title\x1b[0m"),
        Some("Real title".into())
    );
    assert_eq!(clean_label("\u{202e}\u{200b}\u{200f}\u{feff}"), None);
    assert_eq!(
        clean_label("a\u{200e}b\u{202a}c\u{2069}d"),
        Some("abcd".into())
    );
}

#[test]
fn occupant_refusal_formatting_covers_ownership_multiple_blockers_and_automations() {
    assert_eq!(format_occupants(&[]), None);

    let person_terminal = Occupant {
        owner: "The person's terminal",
        short_id: Some("a1b2c3d4".into()),
        label: None,
        next_step: OccupantNextStep::AskPerson,
    };
    assert_eq!(
        format_occupants(std::slice::from_ref(&person_terminal)).as_deref(),
        Some(
            "The person's terminal is running in this worktree (a1b2c3d4). \
             Ask the person before removing this worktree, then try again."
        )
    );

    let chat = Occupant {
        owner: "A chat",
        short_id: Some("7584e428".into()),
        label: Some("metrics".into()),
        next_step: OccupantNextStep::CloseAgent("99998888".into()),
    };
    let third = Occupant {
        owner: "A chat",
        short_id: Some("deadbeef".into()),
        label: None,
        next_step: OccupantNextStep::CloseAgent("deadbeef".into()),
    };
    let fourth = Occupant {
        owner: "Agent work",
        short_id: Some("11223344".into()),
        label: Some("cleanup".into()),
        next_step: OccupantNextStep::CloseAgent("11223344".into()),
    };
    // When all occupants are owned agents, the direct close command applies.
    assert_eq!(
        format_occupants(&[chat.clone(), third.clone(), fourth.clone()]).as_deref(),
        Some(
            "A chat is running in this worktree (7584e428, metrics; deadbeef; 11223344, cleanup). \
             Close it with `cagents agent close 99998888`, then try again."
        )
    );
    // When mixed with unowned work, ask the other owners too.
    assert_eq!(
        format_occupants(&[chat, person_terminal, third, fourth]).as_deref(),
        Some(
            "A chat is running in this worktree (7584e428, metrics; a1b2c3d4; deadbeef; and 1 more). \
             Close your agent with `cagents agent close 99998888`, and ask the owners of the other running work before trying again."
        )
    );

    let automation = Occupant {
        owner: "An automation",
        short_id: None,
        label: None,
        next_step: OccupantNextStep::CancelAutomation,
    };
    assert_eq!(
        format_occupants(&[automation]).as_deref(),
        Some(
            "An automation is running in this worktree. \
             Cancel its automation's run, then try again."
        )
    );
}
