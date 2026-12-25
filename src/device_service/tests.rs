use super::*;
use std::path::Path;

/// Postcard numbers an enum's variants by position, so the CLI, a window
/// and a daemon of one protocol version agree on a variant only while
/// every build has every variant in the same place.
#[test]
fn a_repository_request_keeps_its_appended_wire_tag() {
    assert_eq!(
        postcard::to_allocvec(&Operation::Repository(String::new())).unwrap(),
        [20, 0]
    );
}

/// A device that asks another's daemon to prove a terminal gone depends on
/// both ends numbering the appended variants alike, and on the question and
/// its answer surviving the wire whole.
#[test]
fn a_terminal_close_proof_keeps_its_appended_wire_tags_and_round_trips() {
    use crate::{
        close_proof::{CloseProofReply, CloseProofRequest, KeptPane},
        model::{LaunchRecipe, TerminalContinuity, TerminalExit, TerminalId, TerminalSession},
        workspace_model::removal::TerminalCleanupAuthority,
    };
    let request = CloseProofRequest {
        session: TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: LaunchRecipe::shell(PathBuf::from("/")).unwrap(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Exited {
                last_exit: TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            },
        },
        leave: Vec::new(),
        authority: TerminalCleanupAuthority::Local,
    };
    let operation = Operation::CloseTerminalProof(Box::new(request));
    let encoded = postcard::to_allocvec(&operation).unwrap();
    assert_eq!(encoded[0], 24, "after StageImagePart");
    assert_eq!(
        postcard::from_bytes::<Operation>(&encoded).unwrap(),
        operation
    );
    let staging = Reply::ImageStaging {
        received: 0,
        attachment: None,
    };
    let reply = Reply::TerminalCloseProof(CloseProofReply::Kept(KeptPane::from("kept")));
    let encoded_reply = postcard::to_allocvec(&reply).unwrap();
    assert_eq!(
        encoded_reply[0],
        postcard::to_allocvec(&staging).unwrap()[0] + 1,
        "after ImageStaging"
    );
    assert_eq!(
        postcard::from_bytes::<Reply>(&encoded_reply).unwrap(),
        reply
    );
}

/// A project chooser shows folders, and a link to one is a folder too.
#[test]
fn listing_counts_a_link_to_a_folder_as_a_folder() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("code")).unwrap();
    std::fs::write(root.path().join("notes"), "").unwrap();
    std::os::unix::fs::symlink(root.path().join("code"), root.path().join("linked")).unwrap();
    std::os::unix::fs::symlink(root.path().join("notes"), root.path().join("note-link")).unwrap();
    std::os::unix::fs::symlink(root.path().join("gone"), root.path().join("dangling")).unwrap();
    let Reply::Directory { entries, .. } = execute(Operation::List {
        path: root.path().to_owned(),
    })
    .unwrap() else {
        panic!("a listing replies with a directory");
    };
    let kind = |name: &str| {
        let entry = entries.iter().find(|entry| entry.name == name).unwrap();
        (entry.directory, entry.symlink)
    };
    assert_eq!(kind("code"), (true, false));
    assert_eq!(kind("linked"), (true, true));
    assert_eq!(kind("notes"), (false, false));
    assert_eq!(kind("note-link"), (false, true));
    assert_eq!(kind("dangling"), (false, true));
}

/// One name the reply can't spell leaves that entry out, not the folder.
#[test]
fn listing_leaves_out_a_name_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("readable"), "").unwrap();
    std::fs::write(
        root.path().join(std::ffi::OsStr::from_bytes(b"latin-\xe9")),
        "",
    )
    .unwrap();
    let Reply::Directory { entries, .. } = execute(Operation::List {
        path: root.path().to_owned(),
    })
    .unwrap() else {
        panic!("a listing replies with a directory");
    };
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["readable"]
    );
}

/// A folder larger than one page is read whole, in name order, a page
/// after the last name at a time.
#[test]
fn a_large_folder_is_listed_a_page_at_a_time() {
    let root = tempfile::tempdir().unwrap();
    // Past twice a page, so the device also trims its buffer mid-read.
    let count = 2 * LIST_PAGE_ENTRIES + 5;
    for index in 0..count {
        std::fs::write(root.path().join(format!("{index:05}")), "").unwrap();
    }
    std::fs::create_dir(root.path().join("zz-folder")).unwrap();
    let mut names = Vec::new();
    let mut after = None;
    let mut pages = 0;
    loop {
        let Reply::DirectoryPage { entries, more, .. } = execute(Operation::ListPage {
            path: root.path().to_owned(),
            after: after.clone(),
        })
        .unwrap() else {
            panic!("a page replies with a directory page");
        };
        pages += 1;
        assert!(entries.len() <= LIST_PAGE_ENTRIES);
        after = entries.last().map(|entry| entry.name.clone());
        names.extend(entries);
        if !more {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(names.len(), count + 1);
    assert!(names.windows(2).all(|pair| pair[0].name < pair[1].name));
    assert!(names.last().is_some_and(|entry| entry.directory));
}

/// Another window saving the account list refuses a preference change,
/// such as a rename, at once, in its own words and
/// retryably; the same change is saved once the list is free.
#[test]
fn a_held_account_list_refuses_a_preference_change_retryably_and_changes_nothing() {
    use crate::account::{
        Account,
        registry::Store,
        remote::{LifecycleError, ListHeld},
    };
    let system = Account::system(crate::agent::Provider::Claude);
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    let (current, ()) = store
        .update(|registry| registry.set_label(&system, Some("Home".into())))
        .unwrap();
    let file = directory.path().join("accounts.toml");
    let before = std::fs::read(&file).unwrap();
    let mut proposed = current.clone();
    proposed.set_label(&system, Some("Work".into()));
    let held = store.lock().unwrap();
    assert_eq!(
        update_accounts_in(&store, current.revision(), proposed.clone()).unwrap_err(),
        LifecycleError::ListHeld(ListHeld::Registry)
    );
    assert_eq!(std::fs::read(&file).unwrap(), before);
    drop(held);
    let Reply::AccountRegistry(saved) =
        update_accounts_in(&store, current.revision(), proposed).unwrap()
    else {
        panic!("a preference change replies with the registry");
    };
    let saved: crate::account::registry::Registry = serde_json::from_value(saved).unwrap();
    assert_eq!(saved.label(&system), Some("Work"));
}
#[test]
fn remote_antigravity_preferences_cannot_redirect_a_home() {
    use crate::account::{Account, registry::Store};
    use crate::agent::Provider;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    let provider = Provider::Antigravity;
    let key = uuid::Uuid::new_v4();
    let home = directory.path().join("linked");
    let account = Account::linked(provider, key, home.clone());
    let (current, _) = store
        .update(|registry| registry.link(provider, key, home, None, None, 0))
        .unwrap();
    let mut next = current.clone();
    next.set_label(&account, Some("Work".into()));
    let Reply::AccountRegistry(saved) =
        update_accounts_in(&store, current.revision(), next).unwrap()
    else {
        panic!("expected the updated account registry");
    };
    let current: crate::account::registry::Registry =
        serde_json::from_value(saved.clone()).unwrap();
    assert_eq!(current.label(&account), Some("Work"));
    let mut forged = saved;
    forged["antigravity_account"][0]["linked_home"] = serde_json::json!("/other/home");
    let forged = serde_json::from_value(forged).unwrap();
    assert!(update_accounts_in(&store, current.revision(), forged).is_err());
}

#[test]
fn image_asset_sizes_only_use_receipts_on_this_backend() {
    crate::chat::attachment_assets::with_test_image(|image| {
        let size = std::fs::metadata(&image.path).unwrap().len();
        let reference = image.reference.unwrap();
        let mut missing = reference.clone();
        missing.id = uuid::Uuid::new_v4();
        let mut foreign = reference.clone();
        foreign.device = uuid::Uuid::new_v4();
        let request = Operation::ImageAssetSizes(vec![missing, reference.clone(), foreign]);
        let encoded = postcard::to_allocvec(&request).unwrap();
        let request = postcard::from_bytes(&encoded).unwrap();
        let reply = execute(request).unwrap();
        assert_eq!(reply, Reply::ImageAssetSizes(vec![None, Some(size), None]));
        let encoded = postcard::to_allocvec(&reply).unwrap();
        assert_eq!(postcard::from_bytes::<Reply>(&encoded).unwrap(), reply);
    });
}

#[test]
fn image_asset_operation_reads_backend_receipts_and_refuses_foreign_or_missing_identity() {
    crate::chat::attachment_assets::with_test_image(|backend| {
        let reference = backend.reference.as_ref().unwrap();
        let expected = std::fs::read(&backend.path).unwrap();
        assert_eq!(
            execute(Operation::ReadImageAsset {
                reference: reference.clone()
            })
            .unwrap(),
            Reply::Image(expected)
        );
        let mut missing = reference.clone();
        missing.id = uuid::Uuid::new_v4();
        assert!(
            execute(Operation::ReadImageAsset { reference: missing })
                .unwrap_err()
                .contains("unavailable")
        );
        crate::chat::attachment_assets::with_test_image(|other| {
            assert_ne!(reference.device, other.reference.as_ref().unwrap().device);
            assert!(
                execute(Operation::ReadImageAsset {
                    reference: reference.clone()
                })
                .unwrap_err()
                .contains("another device")
            );
        });
        let operation = Operation::ReadImageAsset {
            reference: reference.clone(),
        };
        let encoded = postcard::to_allocvec(&operation).unwrap();
        assert_eq!(
            encoded[0], 17,
            "new operation appends after ReadImage's existing tag16"
        );
        assert_eq!(
            postcard::from_bytes::<Operation>(&encoded).unwrap(),
            operation
        );
        assert_eq!(
            postcard::to_allocvec(&Operation::ReadImage {
                root: "/backend".into(),
                path: "image.png".into()
            })
            .unwrap()[0],
            16
        );
        let envelope = crate::terminal::ipc::ServerEnvelope {
            version: crate::terminal::ipc::PROTOCOL_VERSION,
            request_id: Some(u64::MAX),
            proof: crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new(uuid::Uuid::new_v4().to_string()),
                boot_id: crate::model::BootId::new(uuid::Uuid::new_v4().to_string()),
                host_incarnation: crate::model::HostIncarnation::new(
                    uuid::Uuid::new_v4().to_string(),
                ),
            },
            message: crate::terminal::ipc::ServerMessage::Response {
                response: crate::terminal::ipc::ServerResponse::DeviceOperation {
                    reply: Reply::Image(vec![0; MAX_DEVICE_IMAGE_BYTES]),
                },
            },
        };
        let mut frame = Vec::new();
        crate::terminal::ipc::write_frame(&mut frame, &envelope).unwrap();
        assert!(frame.len() <= crate::terminal::ipc::MAX_FRAME_BYTES);
        assert_eq!(
            crate::terminal::ipc::read_frame::<crate::terminal::ipc::ServerEnvelope>(
                &mut std::io::Cursor::new(frame)
            )
            .unwrap()
            .unwrap(),
            envelope
        );
    });
}

#[test]
fn image_read_returns_literal_binary_files_on_the_selected_device() {
    let device = tempfile::tempdir().unwrap();
    let path = PathBuf::from(".worktrees/review/docs/tree-fixture-dark-expanded.png");
    std::fs::create_dir_all(device.path().join(path.parent().unwrap())).unwrap();
    let expected = b"\x89PNG\0device bytes";
    std::fs::write(device.path().join(&path), expected).unwrap();
    for path in [path.clone(), device.path().join(&path)] {
        assert_eq!(
            execute(Operation::ReadImage {
                root: device.path().into(),
                path
            })
            .unwrap(),
            Reply::Image(expected.to_vec())
        );
    }
    for path in [
        PathBuf::from(".worktrees/review/docs/tree-fixture-dark-{collapsed,expanded}.png"),
        PathBuf::from(".worktrees/review/docs/tree-real-*.png"),
        PathBuf::from(".worktrees/review/docs/missing.png"),
    ] {
        assert!(
            execute(Operation::ReadImage {
                root: device.path().into(),
                path
            })
            .is_err()
        );
    }
}

#[test]
fn image_read_preserves_explicit_paths_and_rejects_special_files_and_oversize() {
    use std::os::unix::fs::symlink;
    let device = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.png"), b"outside").unwrap();
    symlink(outside.path(), device.path().join("linked")).unwrap();
    assert_eq!(
        read_image_file(device.path(), Path::new("linked/secret.png"), 32).unwrap(),
        b"outside"
    );
    assert_eq!(
        read_image_file(device.path(), &outside.path().join("secret.png"), 32).unwrap(),
        b"outside"
    );
    assert!(read_image_file(device.path(), Path::new("."), 32).is_err());
    let fifo = device.path().join("pipe.png");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (sender, receiver) = std::sync::mpsc::channel();
    let root = device.path().to_path_buf();
    let task = std::thread::spawn(move || {
        sender
            .send(read_image_file(&root, Path::new("pipe.png"), 32))
            .unwrap();
    });
    assert!(
        receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .is_err()
    );
    task.join().unwrap();
    std::fs::write(device.path().join("image.png"), vec![0; 32]).unwrap();
    assert_eq!(
        read_image_file(device.path(), Path::new("image.png"), 32)
            .unwrap()
            .len(),
        32
    );
    std::fs::write(device.path().join("image.png"), vec![0; 33]).unwrap();
    assert!(
        read_image_file(device.path(), Path::new("image.png"), 32)
            .unwrap_err()
            .contains("limit")
    );
    std::fs::File::create(device.path().join("large.png"))
        .unwrap()
        .set_len(MAX_DEVICE_IMAGE_BYTES as u64 + 1)
        .unwrap();
    assert!(
        execute(Operation::ReadImage {
            root: device.path().into(),
            path: "large.png".into()
        })
        .unwrap_err()
        .contains("limit")
    );
}

#[test]
fn image_read_preserves_kernel_parent_components_in_symlink_paths() {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path().join("selected");
    let actual = directory.path().join("actual");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(actual.join("nested")).unwrap();
    std::fs::write(cwd.join("image.png"), b"wrong image").unwrap();
    std::fs::write(actual.join("image.png"), b"correct image").unwrap();
    symlink(actual.join("nested"), cwd.join("link")).unwrap();
    assert_eq!(
        read_image_file(&cwd, Path::new("link/../image.png"), 32).unwrap(),
        b"correct image"
    );
    assert_eq!(
        read_image_file(&cwd, Path::new("../actual/image.png"), 32).unwrap(),
        b"correct image"
    );
}

/// A transcript's images are checked together, each resolved as reading
/// it would be, without opening any of them.
#[test]
fn image_stamps_identify_each_regular_file_without_reading_it() {
    let device = tempfile::tempdir().unwrap();
    std::fs::write(device.path().join("mockup.png"), b"first").unwrap();
    std::fs::create_dir(device.path().join("folder")).unwrap();
    let fifo = device.path().join("pipe.png");
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let stamps = |root: &Path, paths: Vec<PathBuf>| match execute(Operation::ImageStamps {
        root: root.into(),
        paths,
    }) {
        Ok(Reply::ImageStamps(stamps)) => stamps,
        reply => panic!("unexpected reply {reply:?}"),
    };
    let asked = vec![
        "mockup.png".into(),
        device.path().join("mockup.png"),
        "missing.png".into(),
        "folder".into(),
        "pipe.png".into(),
    ];
    let first = stamps(device.path(), asked.clone());
    let stamp = first[0].expect("a regular file has a stamp");
    assert_eq!(stamp.len, 5);
    assert!(stamp.modified.is_some());
    assert_eq!(first, vec![Some(stamp), Some(stamp), None, None, None]);
    // A relative name has nothing to resolve against without a root.
    assert_eq!(
        stamps(Path::new("relative"), vec!["mockup.png".into()]),
        vec![None]
    );

    std::fs::write(device.path().join("mockup.png"), b"rewritten").unwrap();
    assert_ne!(stamps(device.path(), asked)[0], Some(stamp));

    assert!(
        execute(Operation::ImageStamps {
            root: device.path().into(),
            paths: vec!["mockup.png".into(); MAX_IMAGE_STAMPS + 1],
        })
        .is_err()
    );
}

#[test]
fn appended_image_wire_variants_preserve_existing_tags_and_fit_frame_budget() {
    assert_eq!(postcard::to_allocvec(&Operation::Home).unwrap(), vec![0]);
    let previous_tail = Operation::AccountDefault {
        expected_revision: 0,
        provider: crate::agent::Provider::Claude,
        selection: crate::account::preferences::DefaultSelection::Automatic,
    };
    assert_eq!(postcard::to_allocvec(&previous_tail).unwrap()[0], 15);
    assert_eq!(postcard::to_allocvec(&Reply::Saved).unwrap(), vec![10]);
    assert_eq!(
        postcard::to_allocvec(&Reply::SavedUnconfirmed {
            error: String::new()
        })
        .unwrap(),
        vec![13, 0]
    );
    let operation = Operation::ReadImage {
        root: "/device/project".into(),
        path: "image.png".into(),
    };
    let encoded = postcard::to_allocvec(&operation).unwrap();
    assert_eq!(encoded[0], 16);
    assert_eq!(
        postcard::from_bytes::<Operation>(&encoded).unwrap(),
        operation
    );
    let reply = Reply::Image(vec![0; MAX_DEVICE_IMAGE_BYTES]);
    let encoded = postcard::to_allocvec(&reply).unwrap();
    assert_eq!(encoded[0], 14);
    assert!(encoded.len() < crate::terminal::ipc::MAX_FRAME_BYTES - 4000);
    assert_eq!(postcard::from_bytes::<Reply>(&encoded).unwrap(), reply);
}

fn in_a_minute() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(60)
}

fn git_output(root: &std::path::Path, arguments: &[&str]) -> Vec<u8> {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn device_navigation_resolves_a_separate_primary_checkout() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::device_navigation_resolves_a_separate_primary_checkout"
    )) else {
        return;
    };
    let fixture = crate::repository::retained_managed_fixture_directory();
    let root = fixture.path().canonicalize().unwrap();
    let main = root.join("checkout");
    let metadata = root.join("metadata");
    let linked = root.join("linked");
    git_output(
        &root,
        &[
            "init",
            "-b",
            "main",
            "--separate-git-dir",
            "metadata",
            "checkout",
        ],
    );
    git_output(
        &main,
        &[
            "-c",
            "user.name=Cagents",
            "-c",
            "user.email=cagents@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    );
    git_output(&main, &["worktree", "add", "-b", "linked", "../linked"]);
    let nested = main.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let raw = parse_navigation(&git_output(
        &main,
        &["worktree", "list", "--porcelain", "-z"],
    ))
    .unwrap();
    assert_eq!(raw[0].path, metadata);
    assert_eq!(raw[1].path, linked);
    let mut expected = raw.clone();
    expected[0].path = main.clone();
    let read = |directory: &std::path::Path| {
        let Reply::ProjectNavigation(result) = execute(Operation::ProjectNavigation {
            repository: directory.to_owned(),
            kind: crate::model::ProjectKind::Git,
        })
        .unwrap() else {
            panic!("expected navigation reply");
        };
        assert_eq!(result.repository, metadata);
        let name = crate::workspace_model::repository_display_name(
            &result.repository,
            result.separate_primary_checkout(),
        );
        (result.worktrees, name)
    };
    assert_eq!(read(&nested), (expected.clone(), "checkout".into()));
    // A metadata key alone has no backlink, and a linked invocation
    // cannot identify the primary. Preserve both Git records in that case.
    assert_eq!(read(&metadata), (raw.clone(), "metadata".into()));
    assert_eq!(read(&linked), (raw, "metadata".into()));

    git_output(&main, &["config", "core.worktree", "../checkout"]);
    assert_eq!(read(&metadata), (expected.clone(), "checkout".into()));
    assert_eq!(read(&linked), (expected, "checkout".into()));
}

/// Git calls a worktree prunable whenever it can't reach its `.git` file, so
/// the device looks for the folder itself, and drops no record either way.
#[test]
fn device_navigation_says_a_worktree_folder_is_gone_only_when_it_is() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::device_navigation_says_a_worktree_folder_is_gone_only_when_it_is"
    )) else {
        return;
    };
    let fixture = crate::repository::retained_managed_fixture_directory();
    let root = fixture.path().canonicalize().unwrap();
    let main = root.join("main");
    std::fs::create_dir(&main).unwrap();
    git_output(&main, &["init", "-q", "-b", "main"]);
    git_output(&main, &["config", "user.name", "Test"]);
    git_output(&main, &["config", "user.email", "test@example.invalid"]);
    git_output(&main, &["commit", "--allow-empty", "-m", "initial"]);
    let add = |path: &str| {
        let branch = path.replace(['/', '.'], "-");
        let folder = root.join(path);
        git_output(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch.trim_start_matches('-'),
                folder.to_str().unwrap(),
            ],
        );
        folder
    };
    let rows = || {
        let Reply::ProjectNavigation(result) = execute(Operation::ProjectNavigation {
            repository: main.clone(),
            kind: crate::model::ProjectKind::Git,
        })
        .unwrap() else {
            panic!("expected navigation reply");
        };
        result.worktrees
    };
    let gone = |path: &std::path::Path| {
        let rows = rows();
        let row = rows.iter().find(|row| row.path == path);
        row.expect("Git's record is kept").folder_gone()
    };

    // Beside others, as the project's only one, and with `.worktrees` itself.
    let report = add("main/.worktrees/report");
    let notes = add("main/.worktrees/notes");
    assert!(rows().iter().all(|row| row.prunable_reason.is_none()));
    std::fs::remove_dir_all(&report).unwrap();
    assert!(gone(&report));
    assert!(!gone(&notes));
    std::fs::remove_dir_all(&notes).unwrap();
    assert!(gone(&notes));
    std::fs::remove_dir(main.join(".worktrees")).unwrap();
    assert!(gone(&report) && gone(&notes));
    let branch = rows()
        .into_iter()
        .find(|row| row.path == report)
        .and_then(|row| row.branch);
    assert_eq!(branch.as_deref(), Some("refs/heads/main--worktrees-report"));

    // Beside the project, where the folder above holds the project too.
    let sibling = add("sibling");
    std::fs::remove_dir_all(&sibling).unwrap();
    assert!(gone(&sibling));

    // A folder that is there without its `.git` file is Git's to explain.
    let broken = add("main/.worktrees/broken");
    std::fs::remove_file(broken.join(".git")).unwrap();
    assert!(!gone(&broken));
    assert!(
        rows()
            .iter()
            .any(|row| { row.path == broken && row.prunable_reason.is_some() })
    );

    // A disk that isn't mounted: its folder is empty, then missing, then back.
    let disk = root.join("disk");
    let away = root.join("away");
    std::fs::create_dir(&disk).unwrap();
    let portable = add("disk/portable");
    std::fs::rename(&disk, &away).unwrap();
    std::fs::create_dir(&disk).unwrap();
    assert!(!gone(&portable));
    std::fs::remove_dir(&disk).unwrap();
    assert!(!gone(&portable));
    std::fs::rename(&away, &disk).unwrap();
    assert!(!gone(&portable));
    std::fs::write(disk.join("other"), "still mounted").unwrap();
    std::fs::remove_dir_all(&portable).unwrap();
    assert!(gone(&portable));

    // A locked one may be on such a disk, whatever is beside it.
    let locked = add("main/.worktrees/locked");
    git_output(&main, &["worktree", "lock", locked.to_str().unwrap()]);
    std::fs::remove_dir_all(&locked).unwrap();
    assert!(!gone(&locked));

    assert!(!rows()[0].folder_gone());
}

#[test]
fn remote_editor_never_saves_a_truncated_prefix_of_an_oversized_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = PathBuf::from("large.txt");
    let mut original = "x".repeat(2 * 1024 * 1024);
    original.push_str("unseen trailing content\n");
    std::fs::write(directory.path().join(&path), &original).unwrap();
    let read = execute(Operation::Read {
        root: directory.path().into(),
        path: path.clone(),
    });
    let expected = match read {
        Ok(Reply::Text(text)) => text,
        Err(error) => {
            assert!(error.contains("512 KiB"));
            // A window opened before the daemon was fixed can retain this old
            // truncated baseline. The save recheck must reject it as well.
            original[..MAX_TEXT_BYTES as usize + 1].to_owned()
        }
        other => panic!("unexpected remote read reply: {other:?}"),
    };
    let content = expected[..MAX_TEXT_BYTES as usize].to_owned();
    let saved = execute(Operation::Write {
        root: directory.path().into(),
        path: path.clone(),
        expected,
        content,
    });
    assert!(saved.unwrap_err().contains("512 KiB"));
    assert_eq!(
        std::fs::read_to_string(directory.path().join(path)).unwrap(),
        original
    );
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn remote_editor_enforces_encoded_byte_limit_at_read_and_save_boundaries() {
    let directory = tempfile::tempdir().unwrap();
    let path = PathBuf::from("boundary.txt");
    let load = || {
        execute(Operation::Read {
            root: directory.path().into(),
            path: path.clone(),
        })
    };
    let exact = "x".repeat(MAX_TEXT_BYTES as usize);
    std::fs::write(directory.path().join(&path), &exact).unwrap();
    assert!(matches!(load(), Ok(Reply::Text(text)) if text == exact));
    let replacement = "y".repeat(MAX_TEXT_BYTES as usize);
    assert!(matches!(
        execute(Operation::Write {
            root: directory.path().into(),
            path: path.clone(),
            expected: exact.clone(),
            content: replacement.clone()
        }),
        Ok(Reply::Saved)
    ));
    assert_eq!(
        std::fs::read_to_string(directory.path().join(&path)).unwrap(),
        replacement
    );
    let too_large = format!("{exact}z");
    std::fs::write(directory.path().join(&path), &too_large).unwrap();
    assert!(load().unwrap_err().contains("512 KiB"));
    let utf8 = "é".repeat(MAX_TEXT_BYTES as usize / 2);
    assert_eq!(utf8.len() as u64, MAX_TEXT_BYTES);
    std::fs::write(directory.path().join(&path), &utf8).unwrap();
    assert!(matches!(load(), Ok(Reply::Text(text)) if text == utf8));
    std::fs::write(directory.path().join(&path), format!("{utf8}é")).unwrap();
    // The sentinel byte cuts a multibyte character; size must be checked before UTF-8 decode.
    assert!(load().unwrap_err().contains("512 KiB"));
    std::fs::write(directory.path().join(&path), b"binary\0text").unwrap();
    assert!(load().unwrap_err().contains("binary"));
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

/// A window tells which refusals another app can open from the daemon's
/// message, whatever the connection puts before it; other failures,
/// such as a missing file, are not among them.
#[test]
fn read_refusals_are_recognized_from_the_daemons_message() {
    let directory = tempfile::tempdir().unwrap();
    let load = |name: &str, bytes: &[u8]| {
        std::fs::write(directory.path().join(name), bytes).unwrap();
        let error = execute(Operation::Read {
            root: directory.path().into(),
            path: name.into(),
        })
        .unwrap_err();
        // As the window receives it: the daemon's refusal, rendered as
        // the control connection reports it.
        ReadRefusal::recognize(
            &crate::control::ControlError::Remote {
                code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
                message: error,
                retryable: false,
            }
            .to_string(),
        )
    };
    assert_eq!(load("report.pdf", b"%PDF-1.7\0"), Some(ReadRefusal::Binary));
    assert_eq!(load("latin1.txt", b"caf\xe9"), Some(ReadRefusal::NotUtf8));
    assert_eq!(
        load("large.log", &vec![b'x'; MAX_TEXT_BYTES as usize + 1]),
        Some(ReadRefusal::TooLarge)
    );
    let mut photo = vec![b'x'; MAX_TEXT_BYTES as usize + 1];
    photo[4] = 0;
    assert_eq!(load("photo.raw", &photo), Some(ReadRefusal::Binary));
    let missing = execute(Operation::Read {
        root: directory.path().into(),
        path: "missing".into(),
    })
    .unwrap_err();
    assert_eq!(ReadRefusal::recognize(&missing), None);
}

#[test]
fn remote_editor_refuses_save_after_file_grows_beyond_read_limit() {
    let directory = tempfile::tempdir().unwrap();
    let path = PathBuf::from("growing.txt");
    std::fs::write(directory.path().join(&path), "loaded text").unwrap();
    let Ok(Reply::Text(expected)) = execute(Operation::Read {
        root: directory.path().into(),
        path: path.clone(),
    }) else {
        panic!("small file must load")
    };
    let grown = format!("{}unseen trailing content", "x".repeat(2 * 1024 * 1024));
    std::fs::write(directory.path().join(&path), &grown).unwrap();
    let error = execute(Operation::Write {
        root: directory.path().into(),
        path: path.clone(),
        expected,
        content: "edited text".into(),
    })
    .unwrap_err();
    assert!(error.contains("512 KiB"));
    assert_eq!(
        std::fs::read_to_string(directory.path().join(path)).unwrap(),
        grown
    );
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn remote_unstage_before_first_commit_preserves_edits_and_unselected_paths() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    std::fs::create_dir(root.join("selected dir")).unwrap();
    let selected = [
        "-option",
        "selected dir/literal[1].txt",
        "selected dir/second.txt",
    ];
    for name in selected.into_iter().chain(["keep.txt"]) {
        std::fs::write(root.join(name), "staged version\n").unwrap();
    }
    let invoke = |operation| {
        execute(Operation::Git {
            root: root.into(),
            operation,
        })
    };
    invoke(GitOperation::Stage {
        paths: vec!["-option".into(), "selected dir".into(), "keep.txt".into()],
    })
    .unwrap();
    for name in selected {
        std::fs::write(root.join(name), "edited after staging\n").unwrap();
    }
    invoke(GitOperation::Unstage {
        paths: vec!["-option".into(), "selected dir".into()],
    })
    .unwrap();
    assert_eq!(git_output(root, &["ls-files", "-z"]), b"keep.txt\0");
    for name in selected {
        assert_eq!(
            std::fs::read(root.join(name)).unwrap(),
            b"edited after staging\n"
        );
    }
    assert_eq!(
        std::fs::read(root.join("keep.txt")).unwrap(),
        b"staged version\n"
    );
    // An unmatched selection is a harmless no-op, not an index-wide clear.
    invoke(GitOperation::Unstage {
        paths: vec!["absent.txt".into()],
    })
    .unwrap();
    assert_eq!(git_output(root, &["ls-files", "-z"]), b"keep.txt\0");
}

#[test]
fn remote_unstage_preserves_existing_head_restore_behavior() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    for name in ["selected.txt", "keep.txt"] {
        std::fs::write(root.join(name), "committed version\n").unwrap();
    }
    git_output(root, &["add", "--", "selected.txt", "keep.txt"]);
    git_output(root, &["commit", "-q", "-m", "initial"]);
    let head = git_output(root, &["rev-parse", "HEAD"]);
    for name in ["selected.txt", "keep.txt"] {
        std::fs::write(root.join(name), "new staged version\n").unwrap();
    }
    git_output(root, &["add", "--", "selected.txt", "keep.txt"]);
    std::fs::write(root.join("selected.txt"), "edited after staging\n").unwrap();
    execute(Operation::Git {
        root: root.into(),
        operation: GitOperation::Unstage {
            paths: vec!["selected.txt".into()],
        },
    })
    .unwrap();
    assert_eq!(git_output(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git_output(root, &["diff", "--cached", "--name-only", "-z"]),
        b"keep.txt\0"
    );
    assert_eq!(
        git_output(root, &["show", ":selected.txt"]),
        b"committed version\n"
    );
    assert_eq!(
        std::fs::read(root.join("selected.txt")).unwrap(),
        b"edited after staging\n"
    );
}

#[test]
fn remote_unstage_refuses_damaged_head_without_changing_the_index() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("selected.txt"), "working bytes\n").unwrap();
    git_output(root, &["add", "--", "selected.txt"]);
    let tree = git_output(root, &["write-tree"]);
    let valid_commit = git_output(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit-tree",
            std::str::from_utf8(&tree).unwrap().trim(),
            "-m",
            "fixture",
        ],
    );
    let index = root.join(".git/index");
    let before = std::fs::read(&index).unwrap();
    let reference = root.join(".git/refs/heads/main");
    let invoke = || {
        execute(Operation::Git {
            root: root.into(),
            operation: GitOperation::Unstage {
                paths: vec!["selected.txt".into()],
            },
        })
    };
    for content in [
        "broken reference\n",
        "1111111111111111111111111111111111111111\n",
    ] {
        std::fs::write(&reference, content).unwrap();
        assert!(invoke().is_err());
        assert_eq!(std::fs::read(&index).unwrap(), before);
    }
    // An unreadable ref must not become an unborn-branch fallback. Root
    // bypasses ordinary file permissions, so this assertion is non-root.
    if unsafe { libc::geteuid() } != 0 {
        std::fs::write(&reference, valid_commit).unwrap();
        std::fs::set_permissions(&reference, std::fs::Permissions::from_mode(0o000)).unwrap();
        let outcome = invoke();
        std::fs::set_permissions(&reference, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(outcome.is_err());
        assert_eq!(std::fs::read(&index).unwrap(), before);
    }
    std::fs::remove_file(reference).unwrap();
    std::fs::write(root.join(".git/HEAD"), "damaged HEAD\n").unwrap();
    assert!(invoke().is_err());
    assert_eq!(std::fs::read(&index).unwrap(), before);
    assert_eq!(
        std::fs::read(root.join("selected.txt")).unwrap(),
        b"working bytes\n"
    );
}

#[test]
fn device_git_errors_read_like_the_others() {
    const ADDRESS: &str = "https://user:made-up-token@example.invalid/a.git";
    const SHOWN: &str = "https://[redacted]@example.invalid/a.git";
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("a.txt"), "a\n").unwrap();

    // Git quotes a setting that isn't the yes or no it wants.
    git_output(root, &["config", "add.ignoreErrors", ADDRESS]);
    let printed = std::process::Command::new("git")
        .current_dir(root)
        .args(["add", "--", "a.txt"])
        .output()
        .unwrap();
    assert!(!printed.status.success());
    let printed = String::from_utf8(printed.stderr).unwrap();
    assert!(printed.contains(ADDRESS), "{printed}");
    let refused = execute(Operation::Git {
        root: root.into(),
        operation: GitOperation::Stage {
            paths: vec!["a.txt".into()],
        },
    })
    .unwrap_err();
    assert_eq!(refused, printed.replace(ADDRESS, SHOWN));

    // This one stops Git from finding the repository.
    git_output(root, &["config", "core.bare", ADDRESS]);
    let cancellation = crate::process::CancellationToken::new();
    for refused in [
        execute(Operation::Discover { path: root.into() }).unwrap_err(),
        crate::git_lock::common_dir(root, &cancellation).unwrap_err(),
        crate::git_lock::primary_checkout(root, &cancellation).unwrap_err(),
    ] {
        assert!(refused.contains(SHOWN), "{refused}");
        assert!(!refused.contains(ADDRESS), "{refused}");
    }
}

#[test]
fn worktree_creation_uses_the_exact_device_branch_tip() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::worktree_creation_uses_the_exact_device_branch_tip"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path().to_owned();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "--allow-empty", "-m", "main"]);
    git(&["switch", "-c", "feature/start"]);
    git(&["commit", "--allow-empty", "-m", "branch-only commit"]);
    git(&["switch", "main"]);
    // A tag of the same name must not influence the start point.
    git(&["tag", "feature/start", "main"]);
    let create = |repository: PathBuf, name: &str, base: &str| {
        execute(Operation::Git {
            root: root.clone(),
            operation: GitOperation::CreateWorktreeFromBranch {
                repository,
                name: name.into(),
                branch: name.into(),
                base: base.into(),
            },
        })
    };
    let repository = root.canonicalize().unwrap().join(".git");
    git(&["tag", "missing", "main"]);
    assert!(
        create(repository.clone(), "refused", "missing")
            .unwrap_err()
            .contains("no longer exists")
    );
    assert!(
        create(root.join("wrong.git"), "refused", "feature/start")
            .unwrap_err()
            .contains("selected repository")
    );
    assert!(!root.join(".worktrees").exists());

    assert_eq!(
        create(repository, "derived", "feature/start").unwrap(),
        Reply::WorktreeCreated {
            path: root.canonicalize().unwrap().join(".worktrees/derived")
        },
    );
    assert_eq!(
        git(&["-C", ".worktrees/derived", "rev-parse", "HEAD"]),
        git(&["rev-parse", "refs/heads/feature/start"]),
    );
    assert_eq!(
        git(&["-C", ".worktrees/derived", "branch", "--show-current"]),
        "derived\n"
    );
    assert_eq!(git(&["branch", "--show-current"]), "main\n");
}

/// The files the project's setup names are copied as a window's New worktree
/// copies them. Its commands need a terminal, so they aren't run.
#[cfg(feature = "host")]
#[test]
fn a_worktree_made_for_a_phone_or_device_gets_the_setup_files() {
    use std::os::unix::fs::PermissionsExt;

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::a_worktree_made_for_a_phone_or_device_gets_the_setup_files"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path().canonicalize().unwrap();
    git_output(&root, &["init", "-q", "-b", "main"]);
    git_output(&root, &["config", "user.name", "Test"]);
    git_output(&root, &["config", "user.email", "test@example.invalid"]);
    std::fs::write(root.join("tracked"), "committed\n").unwrap();
    git_output(&root, &["add", "tracked"]);
    git_output(&root, &["commit", "-m", "initial"]);
    std::fs::write(root.join("tracked"), "being edited\n").unwrap();
    std::fs::write(root.join(".env"), "KEY=value\n").unwrap();
    std::fs::set_permissions(root.join(".env"), PermissionsExt::from_mode(0o600)).unwrap();
    std::fs::create_dir(root.join(".cagents")).unwrap();
    let config = root.join(".cagents/worktree.toml");
    std::fs::write(
        &config,
        "copy = [\".env\", \"tracked\"]\nsetup = \"touch ran\"\n",
    )
    .unwrap();
    let make = |name: &str| {
        execute(Operation::Git {
            root: root.clone(),
            operation: GitOperation::CreateWorktree {
                name: name.into(),
                branch: name.into(),
            },
        })
    };
    let from_branch = execute(Operation::Git {
        root: root.clone(),
        operation: GitOperation::CreateWorktreeFromBranch {
            repository: root.join(".git"),
            name: "window".into(),
            branch: "window".into(),
            base: "main".into(),
        },
    });
    let window = root.join(".worktrees/window");
    assert_eq!(
        from_branch,
        Ok(Reply::WorktreeCreated {
            path: window.clone()
        })
    );
    let Ok(Reply::Text(told)) = make("phone") else {
        panic!("a worktree");
    };
    assert!(told.contains("setup commands weren't run"), "{told}");
    for worktree in [&window, &root.join(".worktrees/phone")] {
        let copy = worktree.join(".env");
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "KEY=value\n");
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            std::fs::read_to_string(worktree.join("tracked")).unwrap(),
            "committed\n"
        );
        assert!(!worktree.join("ran").exists());
    }

    // A hook that fails makes Git fail with the worktree there. These
    // fixtures run no hooks, so it is told here what Git answers then.
    let hook_failed = Ok(crate::process::ProcessOutput {
        exit_code: Some(1),
        signal: None,
        success: false,
        stdout: Vec::new(),
        stderr: b"hook failed\n".to_vec(),
    });
    let until = std::time::Instant::now() + CHECKOUT_BUDGET;
    let hooked = root.join(".worktrees/hooked");
    git_output(&root, &["worktree", "add", "-q", ".worktrees/hooked"]);
    // Refused because it was there already, so it isn't this request's.
    assert_eq!(
        set_up_checkout(&root, &hooked, true, &hook_failed, until),
        None
    );
    assert!(!hooked.join(".env").exists());
    set_up_checkout(&root, &hooked, false, &hook_failed, until).unwrap();
    assert_eq!(
        std::fs::read_to_string(hooked.join(".env")).unwrap(),
        "KEY=value\n"
    );

    // Out of time, or with a setup that can't be read, the worktree stays.
    std::fs::remove_file(window.join(".env")).unwrap();
    let late = copy_setup_files(&root, &window, std::time::Instant::now()).unwrap();
    assert!(late.contains("took too long"), "{late}");
    assert!(!window.join(".env").exists());
    std::fs::write(&config, "copy = 1\n").unwrap();
    let Ok(Reply::Text(told)) = make("unreadable") else {
        panic!("a worktree");
    };
    assert!(told.contains("weren't all copied"), "{told}");
    assert!(root.join(".worktrees/unreadable/tracked").is_file());
}

/// A hook or a filter can start a watcher or a server that holds Git's output
/// open. These fixtures run no hooks, so a filter does it here.
#[cfg(feature = "host")]
#[test]
fn a_worktree_is_made_when_git_is_done_not_what_it_left_running() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::a_worktree_is_made_when_git_is_done_not_what_it_left_running"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path().canonicalize().unwrap();
    git_output(&root, &["init", "-q", "-b", "main"]);
    git_output(&root, &["config", "user.name", "Test"]);
    git_output(&root, &["config", "user.email", "test@example.invalid"]);
    git_output(&root, &["commit", "--allow-empty", "-m", "initial"]);
    std::fs::write(root.join(".gitattributes"), "watched filter=watch\n").unwrap();
    std::fs::write(root.join("watched"), "content\n").unwrap();
    git_output(&root, &["add", "."]);
    git_output(&root, &["commit", "-m", "watched"]);
    let go = root.join(".git/go");
    let survived = root.join(".git/survived");
    let smudge = format!(
        "(tries=0; while [ ! -e '{}' ] && [ $tries -lt 1200 ]; do sleep 0.05; \
         tries=$((tries + 1)); done; : > '{}') >/dev/null & cat",
        go.display(),
        survived.display()
    );
    git_output(&root, &["config", "filter.watch.smudge", &smudge]);

    execute(Operation::Git {
        root: root.clone(),
        operation: GitOperation::CreateWorktree {
            name: "topic".into(),
            branch: "topic".into(),
        },
    })
    .unwrap();
    assert!(!survived.exists(), "the creation waited for it");
    assert_eq!(
        std::fs::read_to_string(root.join(".worktrees/topic/watched")).unwrap(),
        "content\n"
    );

    std::fs::write(&go, b"").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !survived.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the creation stopped it"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Git keeps a worktree whose files are written when it is stopped in a hook.
#[cfg(feature = "host")]
#[test]
fn a_stopped_checkout_says_whether_the_worktree_is_there() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::a_stopped_checkout_says_whether_the_worktree_is_there"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path().canonicalize().unwrap();
    git_output(&root, &["init", "-q", "-b", "main"]);
    git_output(&root, &["config", "user.name", "Test"]);
    git_output(&root, &["config", "user.email", "test@example.invalid"]);
    git_output(&root, &["commit", "--allow-empty", "-m", "initial"]);
    git_output(
        &root,
        &["worktree", "add", "-b", "topic", ".worktrees/topic"],
    );
    let there = stopped_checkout(&root.join(".worktrees/topic"));
    assert!(there.contains("made with all its files"), "{there}");

    std::fs::remove_file(root.join(".git/worktrees/topic/index")).unwrap();
    for folder in ["topic", "gone"] {
        let gone = stopped_checkout(&root.join(".worktrees").join(folder));
        assert!(gone.contains("before the worktree was made"), "{gone}");
    }
}

/// Git leaves the branch of a checkout that was stopped, and refuses to make
/// it again.
#[cfg(feature = "host")]
#[test]
fn a_branch_a_stopped_checkout_left_is_used_when_asked_again() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::a_branch_a_stopped_checkout_left_is_used_when_asked_again"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path().canonicalize().unwrap();
    git_output(&root, &["init", "-q", "-b", "main"]);
    git_output(&root, &["config", "user.name", "Test"]);
    git_output(&root, &["config", "user.email", "test@example.invalid"]);
    git_output(&root, &["commit", "--allow-empty", "-m", "initial"]);
    let ask = |name: &str, base: Option<&str>| {
        execute(Operation::Git {
            root: root.clone(),
            operation: match base {
                None => GitOperation::CreateWorktree {
                    name: name.into(),
                    branch: name.into(),
                },
                Some(base) => GitOperation::CreateWorktreeFromBranch {
                    repository: root.join(".git"),
                    name: name.into(),
                    branch: name.into(),
                    base: base.into(),
                },
            },
        })
    };
    git_output(&root, &["branch", "left"]);
    git_output(&root, &["branch", "base"]);
    git_output(&root, &["branch", "left-from-base"]);
    git_output(&root, &["branch", "older"]);
    ask("left", None).unwrap();
    git_output(&root, &["commit", "--allow-empty", "-m", "later"]);
    ask("left-from-base", Some("base")).unwrap();
    for name in ["left", "left-from-base"] {
        assert_eq!(
            git_output(
                &root.join(".worktrees").join(name),
                &["branch", "--show-current"]
            ),
            format!("{name}\n").into_bytes()
        );
    }

    // A branch that stands elsewhere isn't what was asked for.
    assert!(ask("older", None).unwrap_err().contains("already exists"));
    assert!(!root.join(".worktrees/older").exists());
}

/// A checkout writes the repository's files, which can take longer than any
/// other Git command here, but not longer than whoever asked waits.
#[cfg(feature = "host")]
#[test]
fn a_worktree_is_checked_out_for_as_long_as_its_asker_waits() {
    use std::time::Instant;

    assert!(CHECKOUT_BUDGET + CHECKOUT_CLEANUP < crate::control::DEVICE_OPERATION_DEADLINE);

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::a_worktree_is_checked_out_for_as_long_as_its_asker_waits"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path().canonicalize().unwrap();
    git_output(&root, &["init", "-q", "-b", "main"]);
    git_output(&root, &["config", "user.name", "Test"]);
    git_output(&root, &["config", "user.email", "test@example.invalid"]);
    git_output(&root, &["commit", "--allow-empty", "-m", "initial"]);
    let gone = root.join(".worktrees/gone");
    git_output(&root, &["worktree", "add", "-b", "gone", ".worktrees/gone"]);
    std::fs::remove_dir_all(&gone).unwrap();

    let create =
        |deadline| create_worktree_command(git_command(&root), "topic", "topic", None, deadline);
    let recreate = |deadline| {
        recreate_worktree_command(
            git_command(&root),
            &crate::repository::RepositoryService::system("git"),
            &root.join(".git"),
            &gone,
            None,
            deadline,
        )
    };

    // Another change to the repository used up the time. The missing
    // worktree's record stays, so it can be asked for again.
    let late = Instant::now();
    assert!(create(late).is_err());
    assert!(recreate(late).is_err());
    assert!(root.join(".git/worktrees/gone").is_dir());

    let deadline = Instant::now() + CHECKOUT_BUDGET;
    for command in [create(deadline).unwrap(), recreate(deadline).unwrap()] {
        let timeout = command.timeout.unwrap();
        assert!(
            timeout > DEVICE_GIT_TIMEOUT && timeout <= CHECKOUT_BUDGET,
            "{timeout:?}"
        );
    }
}

/// Recreate checks a removed worktree's own branch out again where it
/// was: taking over only that worktree's missing record, reading the
/// branch from it, and refusing a branch the record doesn't name, a
/// branch checked out or held by a missing record elsewhere, a gone
/// branch, a locked record, an occupied folder, a symlinked `.worktrees`
/// and a folder outside it that Git doesn't record.
#[test]
fn a_removed_worktree_is_recreated_on_its_own_branch_where_it_was() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::a_removed_worktree_is_recreated_on_its_own_branch_where_it_was"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path().canonicalize().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "--allow-empty", "-m", "main"]);
    git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "feat/report",
        ".worktrees/report",
    ]);
    git(&[
        "-C",
        ".worktrees/report",
        "commit",
        "--allow-empty",
        "-m",
        "report work",
    ]);
    let tip = git(&["rev-parse", "refs/heads/feat/report"]);
    let repository = root.join(".git");
    let path = root.join(".worktrees/report");
    let recreate = |path: &std::path::Path, branch: Option<&str>| {
        execute(Operation::Git {
            root: root.clone(),
            operation: GitOperation::RecreateWorktree {
                repository: repository.clone(),
                path: path.to_path_buf(),
                branch: branch.map(str::to_owned),
            },
        })
    };
    let created = Ok(Reply::WorktreeCreated { path: path.clone() });
    let checked_out = || {
        (
            git(&["-C", ".worktrees/report", "branch", "--show-current"]),
            git(&["-C", ".worktrees/report", "rev-parse", "HEAD"]),
        )
    };

    // Deleted without Git: its record still names the branch, and is
    // taken over.
    assert!(
        recreate(&path, None)
            .unwrap_err()
            .starts_with("Something is already at")
    );
    std::fs::remove_dir_all(&path).unwrap();
    let other_branch = recreate(&path, Some("main")).unwrap_err();
    assert_eq!(
        other_branch,
        format!(
            "Git records the worktree at {} on feat/report, not main.",
            path.display()
        )
    );
    assert_eq!(
        recreated_branch_recorded(&other_branch, "main"),
        Some("feat/report")
    );
    let named = "sk-upload-retries-2024";
    let other_branch = recreate(&path, Some(named)).unwrap_err();
    assert_eq!(
        recreated_branch_recorded(&other_branch, named),
        Some("feat/report")
    );
    assert_eq!(recreate(&path, None), created);
    assert_eq!(checked_out(), ("feat/report\n".into(), tip.clone()));

    // Removed by Git: no record, so the window's branch is the one.
    git(&["worktree", "remove", ".worktrees/report"]);
    assert_eq!(recreate(&path, None).unwrap_err(), RECREATED_BRANCH_UNKNOWN);
    assert!(
        recreate(&path, Some("main"))
            .unwrap_err()
            .starts_with("main is already checked out at")
    );
    assert_eq!(recreate(&path, Some("feat/report")), created);
    assert_eq!(checked_out(), ("feat/report\n".into(), tip));

    // The branch is checked out there now, so nowhere else gets it.
    let other = root.join(".worktrees/other");
    assert!(
        recreate(&other, Some("feat/report"))
            .unwrap_err()
            .starts_with("feat/report is already checked out at")
    );
    git(&["worktree", "remove", ".worktrees/report"]);
    git(&["branch", "-D", "feat/report"]);
    let gone = recreate(&path, Some("feat/report")).unwrap_err();
    assert_eq!(recreated_branch_gone(&gone), Some("feat/report"), "{gone}");
    // The window starts the new branch's name from this one, as it is.
    let named = "sk-upload-retries-2024";
    let gone = recreate(&path, Some(named)).unwrap_err();
    assert_eq!(recreated_branch_gone(&gone), Some(named));
    assert!(
        recreate(&path, Some("-b"))
            .unwrap_err()
            .contains("not a valid branch name")
    );

    // Outside .worktrees, only a folder Git still records.
    git(&["branch", "side"]);
    let outside = root.join("outside");
    assert!(
        recreate(&outside, Some("side"))
            .unwrap_err()
            .starts_with("Only a worktree in the project's .worktrees folder")
    );
    git(&["worktree", "add", "-q", "outside", "side"]);
    std::fs::remove_dir_all(&outside).unwrap();
    assert_eq!(
        recreate(&outside, None),
        Ok(Reply::WorktreeCreated {
            path: outside.clone()
        })
    );
    for escape in [".worktrees/../escape", ".worktrees/report/.."] {
        assert_eq!(
            recreate(&root.join(escape), Some("side")).unwrap_err(),
            "The worktree's folder can't contain `..`."
        );
    }
    assert!(
        recreate(std::path::Path::new(".worktrees/report"), Some("side"))
            .unwrap_err()
            .contains("absolute path")
    );

    // A branch another worktree's missing record holds stays its own.
    git(&["worktree", "add", "-q", "-b", "held", ".worktrees/held"]);
    std::fs::remove_dir_all(root.join(".worktrees/held")).unwrap();
    assert!(
        recreate(&root.join(".worktrees/fresh"), Some("held"))
            .unwrap_err()
            .starts_with("held is already checked out at")
    );

    // A locked record is kept as Git keeps it.
    git(&[
        "worktree",
        "add",
        "-q",
        "--lock",
        "-b",
        "locked",
        ".worktrees/locked",
    ]);
    let locked = root.join(".worktrees/locked");
    std::fs::remove_dir_all(&locked).unwrap();
    let error = recreate(&locked, None).unwrap_err();
    assert!(
        error.starts_with("Git keeps a locked record of a worktree at"),
        "{error}"
    );
    let quoted = |path: &std::path::Path| crate::process::shell_quote(&path.to_string_lossy());
    let unlock = format!(
        "`git -C {} worktree unlock -- {}`",
        quoted(&root),
        quoted(&locked)
    );
    assert!(error.contains(&unlock), "{error}");
    assert!(!locked.exists());

    // The project's .worktrees is never followed out of it.
    std::fs::rename(root.join(".worktrees"), root.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(root.join("elsewhere"), root.join(".worktrees")).unwrap();
    let linked = recreate(&root.join(".worktrees/fresh"), Some("feat/fresh")).unwrap_err();
    assert!(
        linked.contains("symbolic links are not allowed"),
        "{linked}"
    );
    assert!(!root.join("elsewhere/fresh").exists());
    assert!(
        execute(Operation::Git {
            root: root.clone(),
            operation: GitOperation::RecreateWorktree {
                repository: root.join("wrong.git"),
                path: path.clone(),
                branch: Some("main".into()),
            },
        })
        .unwrap_err()
        .contains("selected repository")
    );
    assert_eq!(git(&["branch", "--show-current"]), "main\n");
}

/// A repository with a clean worktree on `feature`, and a commit it made on a
/// detached HEAD and left behind.
fn worktree_that_left_a_commit(root: &std::path::Path) -> (PathBuf, String) {
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    git_output(
        root,
        &["worktree", "add", "-b", "feature", ".worktrees/feature"],
    );
    let checkout = root.join(".worktrees/feature");
    git_output(&checkout, &["checkout", "-q", "--detach"]);
    git_output(&checkout, &["commit", "--allow-empty", "-m", "left behind"]);
    let left = String::from_utf8(git_output(&checkout, &["rev-parse", "HEAD"])).unwrap();
    git_output(&checkout, &["checkout", "-q", "feature"]);
    (checkout, left.trim_end().to_owned())
}

/// Git takes an edit it was told not to look for as no change, and would
/// delete it.
#[test]
fn a_removal_refuses_edits_git_was_told_to_ignore() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::a_removal_refuses_edits_git_was_told_to_ignore"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = &directory.path().canonicalize().unwrap();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    for file in ["assumed", "skipped", "plain"] {
        std::fs::write(root.join(file), "committed\n").unwrap();
    }
    git_output(root, &["add", "."]);
    git_output(root, &["commit", "-m", "initial"]);
    let add = ["worktree", "add", "-b", "feature", ".worktrees/feature"];
    git_output(root, &add);
    let checkout = root.join(".worktrees/feature");
    git_output(
        &checkout,
        &["update-index", "--assume-unchanged", "assumed"],
    );
    git_output(&checkout, &["update-index", "--skip-worktree", "skipped"]);

    // The flags alone lose nothing.
    check_removable_worktree(root, &checkout).unwrap();
    for file in ["assumed", "skipped"] {
        std::fs::write(checkout.join(file), "edited here\n").unwrap();
        assert_eq!(git_output(&checkout, &["status", "--porcelain"]), b"");
        let error = PreparedWorktreeRemoval::prepare(root.clone(), "feature")
            .unwrap()
            .ensure_removable(in_a_minute())
            .unwrap_err();
        assert!(error.starts_with(file), "{error}");
        std::fs::write(checkout.join(file), "committed\n").unwrap();
    }
    // Nor files whose times differ from the index, though the person's Git is
    // set to name those.
    git_output(root, &["config", "diff.autoRefreshIndex", "false"]);
    check_removable_worktree(root, &checkout).unwrap();
    // Neither does a file that isn't there, as in a sparse checkout.
    std::fs::remove_file(checkout.join("skipped")).unwrap();
    check_removable_worktree(root, &checkout).unwrap();

    // A folder in its place goes with what is in it.
    std::fs::create_dir_all(root.join(".git/info")).unwrap();
    std::fs::write(root.join(".git/info/exclude"), "mine\n").unwrap();
    std::fs::create_dir(checkout.join("skipped")).unwrap();
    std::fs::write(checkout.join("skipped/mine"), "only here\n").unwrap();
    let status = ["status", "--porcelain", "--untracked-files=all"];
    assert_eq!(git_output(&checkout, &status), b"");
    let error = check_removable_worktree(root, &checkout).unwrap_err();
    assert!(error.starts_with("skipped was edited"), "{error}");
}

/// The snapshots there are, once everything that no ref holds is dropped.
fn snapshots_after_expiry(root: &std::path::Path) -> Vec<String> {
    git_output(root, &["reflog", "expire", "--expire=now", "--all"]);
    git_output(root, &["gc", "-q", "--prune=now"]);
    let format = "--format=%(refname)";
    let listed = git_output(root, &["for-each-ref", format, "refs/cagents/snapshots/"]);
    String::from_utf8(listed)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_device_removal_saves_commits_the_worktree_moved_away_from() {
    use std::time::{Duration, Instant};
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::a_device_removal_saves_commits_the_worktree_moved_away_from"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = &directory.path().canonicalize().unwrap();
    let (checkout, left) = worktree_that_left_a_commit(root);
    let deadline = Instant::now() + Duration::from_secs(60);
    let removal = || PreparedWorktreeRemoval::prepare(root.clone(), "feature").unwrap();

    // One that fails needs no snapshot: the worktree still has its log.
    let error = removal()
        .remove(deadline, || Err("in use".into()))
        .unwrap_err();
    assert_eq!(error, "in use");
    let refs = ["for-each-ref", "refs/cagents/snapshots/"];
    assert_eq!(git_output(root, &refs), b"");

    // A log that can't be read is refused before any session closes.
    let log = root.join(".git/worktrees/feature/logs/HEAD");
    let whole = std::fs::read(&log).unwrap();
    std::fs::write(&log, "damaged\n").unwrap();
    let error = removal().ensure_removable(in_a_minute()).unwrap_err();
    assert!(error.contains("can't be kept"), "{error}");
    std::fs::write(&log, whole).unwrap();

    let Reply::Text(said) = removal().remove(deadline, || Ok(())).unwrap() else {
        panic!("a removal answers in text");
    };
    assert!(!checkout.exists());
    let snapshots = snapshots_after_expiry(root);
    assert_eq!(snapshots.len(), 1);
    assert!(said.ends_with(&snapshots[0]), "{said}");
    git_output(root, &["cat-file", "-e", &left]);
}

#[test]
fn recreating_a_missing_worktree_saves_commits_it_moved_away_from() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::recreating_a_missing_worktree_saves_commits_it_moved_away_from"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = &directory.path().canonicalize().unwrap();
    let (checkout, left) = worktree_that_left_a_commit(root);
    let recreate = || {
        execute(Operation::Git {
            root: root.clone(),
            operation: GitOperation::RecreateWorktree {
                repository: root.join(".git"),
                path: checkout.clone(),
                branch: Some("feature".into()),
            },
        })
    };
    std::fs::remove_dir_all(&checkout).unwrap();
    let log = root.join(".git/worktrees/feature/logs/HEAD");
    let whole = std::fs::read(&log).unwrap();
    std::fs::write(&log, "damaged\n").unwrap();
    let error = recreate().unwrap_err();
    assert!(error.contains("can't be kept"), "{error}");
    assert!(!checkout.exists() && log.exists());
    std::fs::write(&log, whole).unwrap();

    let path = checkout.clone();
    assert_eq!(recreate(), Ok(Reply::WorktreeCreated { path }));
    assert_eq!(snapshots_after_expiry(root).len(), 1);
    git_output(root, &["cat-file", "-e", &left]);
}

/// Recreating retires Git's record of the missing worktree, which is all that
/// has what was staged there.
#[test]
fn recreating_a_missing_worktree_keeps_its_staged_changes() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::recreating_a_missing_worktree_keeps_its_staged_changes"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = &directory.path().canonicalize().unwrap();
    let (checkout, _) = worktree_that_left_a_commit(root);
    std::fs::write(checkout.join("new.txt"), "only staged\n").unwrap();
    git_output(&checkout, &["add", "new.txt"]);
    std::fs::remove_dir_all(&checkout).unwrap();
    let run = |operation| {
        execute(Operation::Git {
            root: root.clone(),
            operation,
        })
    };
    let recreate = || {
        run(GitOperation::RecreateWorktree {
            repository: root.join(".git"),
            path: checkout.clone(),
            branch: Some("feature".into()),
        })
    };
    let error = recreate().unwrap_err();
    assert!(error.contains("still keeps staged changes"), "{error}");
    assert!(error.contains("a folder with another name"), "{error}");
    let kept = || {
        git_output(
            root,
            &["--git-dir=.git/worktrees/feature", "show", ":new.txt"],
        )
    };
    assert_eq!(kept(), b"only staged\n");
    assert_eq!(
        git_output(root, &["for-each-ref", "refs/cagents/snapshots/"]),
        b""
    );

    // Which the window's dialog makes next, on a new branch.
    let created = run(GitOperation::CreateWorktreeFromBranch {
        repository: root.join(".git"),
        name: "feature-2".into(),
        branch: "feature-2".into(),
        base: "feature".into(),
    });
    let path = root.join(".worktrees/feature-2");
    assert_eq!(created, Ok(Reply::WorktreeCreated { path }));
    assert_eq!(kept(), b"only staged\n");

    git_output(root, &["worktree", "remove", ".worktrees/feature"]);
    let path = checkout.clone();
    assert_eq!(recreate(), Ok(Reply::WorktreeCreated { path }));
}

/// Outside the project it may be on a disk that isn't connected, and Git's
/// record is what finds it again. Inside, somebody deleted the folder.
#[test]
fn recreating_tells_a_deleted_parent_folder_from_a_disk_that_is_away() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::recreating_tells_a_deleted_parent_folder_from_a_disk_that_is_away"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = &directory.path().canonicalize().unwrap();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    let recreate = |path: &std::path::Path, branch: &str| {
        execute(Operation::Git {
            root: root.clone(),
            operation: GitOperation::RecreateWorktree {
                repository: root.join(".git"),
                path: path.to_path_buf(),
                branch: Some(branch.into()),
            },
        })
    };
    let elsewhere = crate::repository::retained_managed_fixture_directory();
    let elsewhere = elsewhere.path().canonicalize().unwrap();
    let disk = elsewhere.join("disk");
    let path = disk.join("feature");
    let add = ["worktree", "add", "-b", "feature", path.to_str().unwrap()];
    git_output(root, &add);
    std::fs::rename(&disk, elsewhere.join("away")).unwrap();
    let error = recreate(&path, "feature").unwrap_err();
    assert!(error.contains("a disk that isn't connected"), "{error}");
    assert!(!disk.exists());
    std::fs::rename(elsewhere.join("away"), &disk).unwrap();
    git_output(&path, &["status"]);

    for folder in [".worktrees", "trees"] {
        let branch = folder.trim_start_matches('.');
        let path = root.join(folder).join(branch);
        let add = ["worktree", "add", "-b", branch, path.to_str().unwrap()];
        git_output(root, &add);
        std::fs::remove_dir_all(root.join(folder)).unwrap();
        let created = Ok(Reply::WorktreeCreated { path: path.clone() });
        assert_eq!(recreate(&path, branch), created);
    }
}

/// Git keeps a missing worktree's detached HEAD and index in its record, which
/// recreating it would replace.
#[test]
fn recreating_a_missing_worktree_keeps_the_work_only_its_record_holds() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::recreating_a_missing_worktree_keeps_the_work_only_its_record_holds"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path().canonicalize().unwrap();
    git_output(&root, &["init", "-q", "-b", "main"]);
    git_output(&root, &["config", "user.name", "Test"]);
    git_output(&root, &["config", "user.email", "test@example.invalid"]);
    git_output(&root, &["commit", "--allow-empty", "-m", "initial"]);
    for (name, work) in [
        ("detached", "1 commit on no branch"),
        ("staged", "staged changes"),
    ] {
        let path = root.join(".worktrees").join(name);
        let folder = path.to_str().unwrap();
        git_output(&root, &["worktree", "add", "-q", "-b", name, folder]);
        if name == "detached" {
            git_output(&path, &["checkout", "-q", "--detach"]);
            git_output(&path, &["commit", "--allow-empty", "-m", "only here"]);
        } else {
            std::fs::write(path.join("staged"), "only here\n").unwrap();
            git_output(&path, &["add", "staged"]);
        }
        std::fs::remove_dir_all(&path).unwrap();
        let recreate = || {
            execute(Operation::Git {
                root: root.clone(),
                operation: GitOperation::RecreateWorktree {
                    repository: root.join(".git"),
                    path: path.clone(),
                    branch: Some(name.into()),
                },
            })
        };
        let refused = recreate().unwrap_err();
        assert!(refused.contains(work), "{refused}");
        assert!(!path.exists());
        assert!(
            root.join(".git/worktrees")
                .join(name)
                .join("HEAD")
                .is_file()
        );

        // Discarded as the refusal says, it can be made again.
        git_output(&root, &["worktree", "remove", "--force", folder]);
        assert_eq!(
            recreate(),
            Ok(Reply::WorktreeCreated { path: path.clone() })
        );
    }
}

#[test]
fn final_device_worktree_removal_preserves_a_new_untracked_file() {
    use std::time::{Duration, Instant};

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::final_device_worktree_removal_preserves_a_new_untracked_file"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    git_output(
        root,
        &["worktree", "add", "-b", "feature", ".worktrees/feature"],
    );
    git_output(root, &["config", "status.showUntrackedFiles", "no"]);

    let draft = root.join(".worktrees/feature/notes.txt");
    let remove = |meanwhile: &dyn Fn()| {
        PreparedWorktreeRemoval::prepare(root.to_owned(), "feature")
            .unwrap()
            .remove(Instant::now() + Duration::from_secs(60), || {
                meanwhile();
                Ok(())
            })
    };
    // An editor can save new work after the preflight census.
    let error = remove(&|| std::fs::write(&draft, "unsaved in Git\n").unwrap()).unwrap_err();
    assert!(error.contains("changed or untracked files"), "{error}");
    assert_eq!(std::fs::read_to_string(&draft).unwrap(), "unsaved in Git\n");
    assert_eq!(
        git_output(root, &["config", "--get", "status.showUntrackedFiles"]),
        b"no\n"
    );
    std::fs::remove_file(&draft).unwrap();
    remove(&|| {}).unwrap();
    assert!(!root.join(".worktrees/feature").exists());
}

/// The files go once the person has their answer, and Git no longer looks into
/// the folder by then.
#[test]
fn a_device_removal_refuses_what_it_cannot_delete_or_would_lose() {
    use std::{
        fs::{self, Permissions},
        os::unix::fs::PermissionsExt as _,
        time::{Duration, Instant},
    };

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::a_device_removal_refuses_what_it_cannot_delete_or_would_lose"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    git_output(
        root,
        &["worktree", "add", "-b", "feature", ".worktrees/feature"],
    );
    let checkout = root.join(".worktrees/feature");
    let remove = |meanwhile: &dyn Fn()| {
        PreparedWorktreeRemoval::prepare(root.to_owned(), "feature")
            .unwrap()
            .remove(Instant::now() + Duration::from_secs(60), || {
                meanwhile();
                Ok(())
            })
    };

    fs::create_dir_all(root.join(".git/info")).unwrap();
    fs::write(root.join(".git/info/exclude"), "/target/\n").unwrap();
    let target = checkout.join("target");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, Permissions::from_mode(0o000)).unwrap();
    let removal = PreparedWorktreeRemoval::prepare(root.to_owned(), "feature").unwrap();
    // Before any session closes, and once more when the removal begins.
    let early = removal.ensure_removable(in_a_minute());
    let refused = remove(&|| {});
    assert!(checkout.is_dir());
    fs::set_permissions(&target, Permissions::from_mode(0o700)).unwrap();
    let error = refused.unwrap_err();
    assert!(error.contains("target can't be read"), "{error}");
    assert_eq!(early.unwrap_err(), error);
    removal.ensure_removable(in_a_minute()).unwrap();
    let error = removal.ensure_removable(Instant::now()).unwrap_err();
    assert_eq!(error, REMOVAL_TOO_LATE);

    let head = String::from_utf8(git_output(root, &["rev-parse", "HEAD"])).unwrap();
    let gitlink = format!("160000,{},vendored", head.trim());
    let modules = "[submodule \"vendored\"]\n\tpath = vendored\n\turl = ./vendored\n";
    fs::write(checkout.join(".gitmodules"), modules).unwrap();
    git_output(&checkout, &["add", ".gitmodules"]);
    git_output(
        &checkout,
        &["update-index", "--add", "--cacheinfo", &gitlink],
    );
    git_output(&checkout, &["commit", "-q", "-m", "gitlink"]);
    let vendored = checkout.join("vendored");
    fs::create_dir_all(&vendored).unwrap();
    let error = remove(&|| {
        // At the recorded commit, so that Git's status shows nothing.
        git_output(&vendored, &["clone", "-q", root.to_str().unwrap(), "."]);
    })
    .unwrap_err();
    assert!(error.contains("submodules"), "{error}");
    assert!(vendored.join(".git").is_dir());

    fs::remove_dir_all(vendored.join(".git")).unwrap();
    remove(&|| {}).unwrap();
    assert!(!checkout.exists());
}

/// Killed at the worst moment, a removal has taken the folder away while Git
/// still knows the worktree.
#[test]
fn a_device_removal_cut_short_can_be_tried_again() {
    use crate::process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput,
        SystemProcessExecutor,
    };
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    /// Ends the removal once the folder was taken away.
    struct Killed;

    impl ProcessExecutor for Killed {
        fn execute(
            &self,
            command: &CommandSpec,
            token: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            if command
                .arguments
                .iter()
                .any(|argument| argument.to_string_lossy().contains(".cagents-deleted-"))
            {
                std::panic::resume_unwind(Box::new("killed"));
            }
            SystemProcessExecutor.execute(command, token)
        }
    }

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::a_device_removal_cut_short_can_be_tried_again"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    git_output(
        root,
        &["worktree", "add", "-b", "feature", ".worktrees/feature"],
    );
    let checkout = root.join(".worktrees/feature");
    let prepare = || PreparedWorktreeRemoval::prepare(root.to_owned(), "feature").unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);

    let service = crate::repository::RepositoryService::new("git", Arc::new(Killed));
    let removing =
        std::panic::AssertUnwindSafe(|| prepare().remove_with(deadline, || Ok(()), &service));
    std::panic::catch_unwind(removing).unwrap_err();
    assert!(!checkout.exists());

    // Asking for it again puts the folder back first.
    let again = prepare();
    assert!(checkout.join(".git").is_file());
    again.remove(deadline, || Ok(())).unwrap();
    assert!(!checkout.exists());
    let left = String::from_utf8(git_output(root, &["worktree", "list", "--porcelain"])).unwrap();
    assert!(!left.contains("feature"), "{left}");
}

#[test]
fn device_removal_preserves_an_ignored_nested_worktree() {
    use std::time::{Duration, Instant};

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::device_removal_preserves_an_ignored_nested_worktree"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    std::fs::create_dir_all(root.join(".git/info")).unwrap();
    std::fs::write(root.join(".git/info/exclude"), ".worktrees/\n").unwrap();
    let parent = ".worktrees/parent";
    let nested = ".worktrees/parent/.worktrees/nested";
    git_output(root, &["worktree", "add", "-b", "parent", parent]);
    let removal = PreparedWorktreeRemoval::prepare(root.to_owned(), "parent").unwrap();
    removal.ensure_removable(in_a_minute()).unwrap();

    let draft = root.join(nested).join("draft.txt");
    let failure = removal
        .remove(Instant::now() + Duration::from_secs(60), || {
            git_output(root, &["worktree", "add", "-b", "nested", nested]);
            std::fs::write(&draft, "uncommitted work\n").unwrap();
            Ok(())
        })
        .unwrap_err();
    assert!(failure.contains("another registered worktree"), "{failure}");
    assert_eq!(
        std::fs::read_to_string(&draft).unwrap(),
        "uncommitted work\n"
    );

    let failure = check_removable_worktree(root, &root.join(parent)).unwrap_err();
    assert!(failure.contains("another registered worktree"), "{failure}");
}

#[test]
fn final_device_worktree_removal_preserves_a_replacement_checkout() {
    use std::time::{Duration, Instant};

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::final_device_worktree_removal_preserves_a_replacement_checkout"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    git_output(
        root,
        &["worktree", "add", "-b", "feature", ".worktrees/feature"],
    );

    let prepare = || PreparedWorktreeRemoval::prepare(root.into(), "feature").unwrap();
    let error = prepare().remove(Instant::now(), || Ok(())).unwrap_err();
    assert!(error.contains("too long to start"), "{error}");
    assert!(root.join(".worktrees/feature").is_dir());

    let error = prepare()
        .remove(Instant::now() + Duration::from_secs(60), || {
            git_output(
                root,
                &["worktree", "move", ".worktrees/feature", ".worktrees/moved"],
            );
            git_output(
                root,
                &["worktree", "add", "-b", "replacement", ".worktrees/feature"],
            );
            Ok(())
        })
        .unwrap_err();
    assert_eq!(error, WORKTREE_CHANGED);
    assert!(root.join(".worktrees/moved").is_dir());
    assert!(root.join(".worktrees/feature").is_dir());
}

/// A removal that cannot identify the confirmed checkout refuses as a
/// changed worktree, which a window confirms again, rather than with an
/// operating-system error.
#[test]
fn device_worktree_removal_refuses_a_missing_or_swapped_checkout_as_changed() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::device_worktree_removal_refuses_a_missing_or_swapped_checkout_as_changed"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    std::fs::create_dir_all(root.join(".git/info")).unwrap();
    std::fs::write(root.join(".git/info/exclude"), ".worktrees/\n").unwrap();
    git_output(
        root,
        &["worktree", "add", "-b", "feature", ".worktrees/feature"],
    );
    let checkout = root.join(".worktrees/feature");
    let moved = root.join("moved");
    let refusal = || {
        PreparedWorktreeRemoval::prepare(root.to_owned(), "feature")
            .err()
            .expect("the confirmed checkout is not there")
    };

    std::fs::rename(&checkout, &moved).unwrap();
    assert_eq!(refusal(), WORKTREE_CHANGED, "missing");
    // Its window asks again, and the device then says why it refuses.
    let check = check_removable_worktree(root, &checkout).unwrap_err();
    assert!(check.contains("repair its Git registration"), "{check}");

    std::os::unix::fs::symlink(&moved, &checkout).unwrap();
    assert_eq!(refusal(), WORKTREE_CHANGED, "symbolic link");
    std::fs::remove_file(&checkout).unwrap();

    std::fs::write(&checkout, "a file").unwrap();
    assert_eq!(refusal(), WORKTREE_CHANGED, "file");
    std::fs::remove_file(&checkout).unwrap();

    // Git would read a plain directory as part of the main checkout.
    std::fs::create_dir(&checkout).unwrap();
    assert_eq!(refusal(), WORKTREE_CHANGED, "plain directory");
    std::fs::remove_dir(&checkout).unwrap();

    std::fs::rename(&moved, &checkout).unwrap();
    let removal = PreparedWorktreeRemoval::prepare(root.to_owned(), "feature").unwrap();
    let admin = removal.admin.path().to_owned();
    let moved_admin = root.join("moved-admin");
    std::fs::rename(&admin, &moved_admin).unwrap();
    assert_eq!(
        refusal(),
        WORKTREE_CHANGED,
        "missing administrative directory"
    );
    assert_eq!(removal.ensure_current().unwrap_err(), WORKTREE_CHANGED);
    std::fs::rename(&moved_admin, &admin).unwrap();

    let gitfile = checkout.join(".git");
    let original = std::fs::read(&gitfile).unwrap();
    std::fs::write(&gitfile, "invalid gitfile").unwrap();
    assert_eq!(refusal(), WORKTREE_CHANGED, "invalid gitfile");
    assert_eq!(
        removal.ensure_removable(in_a_minute()).unwrap_err(),
        WORKTREE_CHANGED
    );
    std::fs::write(&gitfile, original).unwrap();
    removal.ensure_removable(in_a_minute()).unwrap();
}

/// Preflight returns the exact checkout and Git registration identity. Any
/// swap of the checkout directory or its Git registration before confirmation
/// must refuse as a changed worktree, leaving the replacement untouched.
#[test]
fn bound_device_worktree_removal_refuses_changed_checkout_or_registration_after_preflight() {
    use crate::device_service::worktree_removal::CheckOutcome;
    use std::time::{Duration, Instant};

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::bound_device_worktree_removal_refuses_changed_checkout_or_registration_after_preflight"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    std::fs::create_dir_all(root.join(".git/info")).unwrap();
    std::fs::write(root.join(".git/info/exclude"), ".worktrees/\n").unwrap();
    git_output(
        root,
        &["worktree", "add", "-b", "feature", ".worktrees/feature"],
    );

    let preflight = || match check_worktree_removal(root.to_owned(), "feature").unwrap() {
        CheckOutcome::Removable(identity) => identity,
        CheckOutcome::Refused(refusal) => panic!("expected removable worktree, got: {refusal}"),
    };

    // 1. Move the inspected checkout away and add a different linked checkout
    // at the same path before confirmation.
    let original = preflight();
    git_output(
        root,
        &["worktree", "move", ".worktrees/feature", ".worktrees/moved"],
    );
    git_output(
        root,
        &["worktree", "add", "-b", "replacement", ".worktrees/feature"],
    );
    assert_eq!(
        PreparedWorktreeRemoval::prepare_expected(root.to_owned(), "feature", Some(&original))
            .err()
            .as_deref(),
        Some(WORKTREE_CHANGED),
        "different linked checkout at same path must be refused"
    );
    assert!(root.join(".worktrees/feature").is_dir());
    assert!(root.join(".worktrees/moved").is_dir());

    // 2. Replace the checkout directory in place while keeping the same Git
    // admin registration.
    let replacement = preflight();
    let checkout = root.join(".worktrees/feature");
    let stashed = root.join("stashed");
    std::fs::rename(&checkout, &stashed).unwrap();
    std::fs::create_dir(&checkout).unwrap();
    std::fs::copy(stashed.join(".git"), checkout.join(".git")).unwrap();
    assert_eq!(
        PreparedWorktreeRemoval::prepare_expected(root.to_owned(), "feature", Some(&replacement))
            .err()
            .as_deref(),
        Some(WORKTREE_CHANGED),
        "replaced checkout directory sharing admin dir must be refused"
    );
    std::fs::remove_dir_all(&checkout).unwrap();
    std::fs::rename(&stashed, &checkout).unwrap();

    // 3. Remove and recreate a linked checkout at the same path (fresh Git
    // registration even if the admin path name is reused).
    let recreated_before = preflight();
    git_output(root, &["worktree", "remove", ".worktrees/feature"]);
    git_output(
        root,
        &["worktree", "add", "-b", "recreated", ".worktrees/feature"],
    );
    assert_eq!(
        PreparedWorktreeRemoval::prepare_expected(
            root.to_owned(),
            "feature",
            Some(&recreated_before)
        )
        .err()
        .as_deref(),
        Some(WORKTREE_CHANGED),
        "removed and recreated worktree at same path must be refused"
    );

    // 4. Same checkout directory, altered Git registration (rewritten admin
    // gitdir or checkout .git file).
    let reg_before = preflight();
    let admin_gitdir = reg_before.admin_dir.join("gitdir");
    let gitdir_bytes = std::fs::read(&admin_gitdir).unwrap();
    std::fs::write(&admin_gitdir, &gitdir_bytes).unwrap();
    // Rewrite via a fresh file so inode/ctime always changes even on coarse
    // timestamp filesystems.
    let replacement_gitdir = reg_before.admin_dir.join("gitdir.new");
    std::fs::write(&replacement_gitdir, &gitdir_bytes).unwrap();
    std::fs::rename(&replacement_gitdir, &admin_gitdir).unwrap();
    assert_eq!(
        PreparedWorktreeRemoval::prepare_expected(root.to_owned(), "feature", Some(&reg_before))
            .err()
            .as_deref(),
        Some(WORKTREE_CHANGED),
        "replaced admin gitdir registration must be refused"
    );

    // 5. Crossed Git registration (`.worktrees/feature/.git` pointing to a
    // sibling worktree's admin dir while `.git/worktrees/feature/gitdir` still
    // points back to `.worktrees/feature/.git`) must be refused.
    git_output(
        root,
        &["worktree", "add", "-b", "sibling", ".worktrees/sibling"],
    );
    let feature_gitfile = checkout.join(".git");
    let original_gitfile = std::fs::read(&feature_gitfile).unwrap();
    let sibling_gitfile = std::fs::read(root.join(".worktrees/sibling/.git")).unwrap();
    std::fs::write(&feature_gitfile, &sibling_gitfile).unwrap();
    assert_eq!(
        check_worktree_removal(root.to_owned(), "feature").unwrap(),
        CheckOutcome::Refused(WORKTREE_CHANGED.into()),
        "crossed Git registration must be refused during preflight"
    );
    assert_eq!(
        PreparedWorktreeRemoval::prepare(root.to_owned(), "feature")
            .err()
            .as_deref(),
        Some(WORKTREE_CHANGED),
        "crossed Git registration must be refused during prepare"
    );
    std::fs::write(&feature_gitfile, &original_gitfile).unwrap();
    git_output(root, &["worktree", "remove", ".worktrees/sibling"]);

    // 6. Registration mutation after `prepare_expected` succeeds is still
    // caught by `ensure_removable` and `ensure_directories_current`.
    let prepared_before = preflight();
    let prepared = PreparedWorktreeRemoval::prepare_expected(
        root.to_owned(),
        "feature",
        Some(&prepared_before),
    )
    .unwrap();
    let gitdir_path = prepared_before.admin_dir.join("gitdir");
    let gitdir_saved = std::fs::read(&gitdir_path).unwrap();
    let gitdir_swapped = prepared_before.admin_dir.join("gitdir.swapped");
    std::fs::write(&gitdir_swapped, &gitdir_saved).unwrap();
    std::fs::rename(&gitdir_swapped, &gitdir_path).unwrap();
    assert_eq!(
        prepared.ensure_directories_current().unwrap_err(),
        WORKTREE_CHANGED
    );
    assert_eq!(
        prepared.ensure_removable(in_a_minute()).unwrap_err(),
        WORKTREE_CHANGED
    );

    // 7. Missing/prunable checkout still gives the specific Git refusal on
    // preflight rather than a generic OS error, whereas a plain directory
    // without `.git` refuses as changed even if the main checkout is dirty.
    std::fs::rename(&checkout, &stashed).unwrap();
    match check_worktree_removal(root.to_owned(), "feature").unwrap() {
        CheckOutcome::Refused(refusal) => {
            assert!(refusal.contains("repair its Git registration"), "{refusal}");
        }
        CheckOutcome::Removable(_) => panic!("missing checkout must be refused"),
    }
    std::fs::write(root.join("main-untracked"), "dirty main").unwrap();
    std::fs::create_dir(&checkout).unwrap();
    assert_eq!(
        check_worktree_removal(root.to_owned(), "feature").unwrap(),
        CheckOutcome::Refused(WORKTREE_CHANGED.into())
    );
    std::fs::remove_dir(&checkout).unwrap();
    std::fs::remove_file(root.join("main-untracked")).unwrap();
    std::fs::rename(&stashed, &checkout).unwrap();

    // 8. Fresh preflight matches the current checkout and removes it cleanly.
    let fresh = preflight();
    PreparedWorktreeRemoval::prepare_expected(root.to_owned(), "feature", Some(&fresh))
        .unwrap()
        .remove(Instant::now() + Duration::from_secs(60), || Ok(()))
        .unwrap();
    assert!(!checkout.exists());
}

#[test]
fn final_device_worktree_removal_rechecks_checkout_after_registration_read() {
    use crate::process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput,
        SystemProcessExecutor,
    };
    use crate::repository::RepositoryService;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    struct ReplaceCheckout(PathBuf);

    impl ProcessExecutor for ReplaceCheckout {
        fn execute(
            &self,
            command: &CommandSpec,
            token: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let output = SystemProcessExecutor.execute(command, token)?;
            if command
                .arguments
                .ends_with(&["worktree", "list", "--porcelain", "-z"].map(Into::into))
            {
                assert!(output.success);
                let moved = self.0.with_file_name("moved");
                std::fs::rename(&self.0, &moved).unwrap();
                std::fs::create_dir(&self.0).unwrap();
                // Keep the original registration valid and the replacement clean.
                std::fs::copy(moved.join(".git"), self.0.join(".git")).unwrap();
                std::fs::write(self.0.join("notes.txt"), "replacement work").unwrap();
            }
            Ok(output)
        }
    }

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::final_device_worktree_removal_rechecks_checkout_after_registration_read"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    std::fs::create_dir_all(root.join(".git/info")).unwrap();
    std::fs::write(root.join(".git/info/exclude"), "notes.txt\n").unwrap();
    git_output(
        root,
        &["worktree", "add", "-b", "feature", ".worktrees/feature"],
    );
    let checkout = root.join(".worktrees/feature");
    let service = RepositoryService::new("git", Arc::new(ReplaceCheckout(checkout.clone())));
    let failure = PreparedWorktreeRemoval::prepare(root.to_owned(), "feature")
        .unwrap()
        .remove_with(
            Instant::now() + Duration::from_secs(60),
            || Ok(()),
            &service,
        )
        .unwrap_err();

    assert_eq!(failure, WORKTREE_CHANGED);
    assert!(checkout.with_file_name("moved").join(".git").is_file());
    assert_eq!(
        std::fs::read_to_string(checkout.join("notes.txt")).unwrap(),
        "replacement work"
    );
    assert!(root.join(".git/worktrees/feature/gitdir").is_file());
}

#[test]
fn final_device_worktree_removal_may_take_what_is_left_of_the_request() {
    use crate::process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput,
        SystemProcessExecutor,
    };
    use crate::repository::RepositoryService;
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    /// Keeps how long each `git worktree remove` may take.
    struct RemovalTimeouts(Arc<Mutex<Vec<Option<Duration>>>>);

    impl ProcessExecutor for RemovalTimeouts {
        fn execute(
            &self,
            command: &CommandSpec,
            token: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            if command
                .arguments
                .windows(2)
                .any(|pair| pair[0] == "worktree" && pair[1] == "remove")
            {
                self.0.lock().unwrap().push(command.timeout);
            }
            SystemProcessExecutor.execute(command, token)
        }
    }

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::final_device_worktree_removal_may_take_what_is_left_of_the_request"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path();
    git_output(root, &["init", "-q", "-b", "main"]);
    git_output(root, &["config", "user.name", "Test"]);
    git_output(root, &["config", "user.email", "test@example.invalid"]);
    git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
    git_output(
        root,
        &["worktree", "add", "-b", "feature", ".worktrees/feature"],
    );
    let timeouts = Arc::new(Mutex::new(Vec::new()));
    let service = RepositoryService::new("git", Arc::new(RemovalTimeouts(timeouts.clone())));
    let request = Duration::from_secs(100);
    PreparedWorktreeRemoval::prepare(root.to_owned(), "feature")
        .unwrap()
        .remove_with(Instant::now() + request, || Ok(()), &service)
        .unwrap();

    assert!(!root.join(".worktrees/feature").exists());
    let timeouts = timeouts.lock().unwrap();
    let [Some(timeout)] = timeouts[..] else {
        panic!("one bounded removal, not {timeouts:?}");
    };
    assert!(
        timeout > DEVICE_GIT_TIMEOUT && timeout <= request,
        "{timeout:?}"
    );
}

#[test]
fn final_device_worktree_removal_fences_detached_head() {
    use std::time::{Duration, Instant};

    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::final_device_worktree_removal_fences_detached_head"
    )) else {
        return;
    };
    for format in ["files", "reftable"] {
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path();
        let init = std::process::Command::new("git")
            .current_dir(root)
            .env_remove("GIT_DEFAULT_REF_FORMAT")
            .args([
                "-c",
                &format!("init.defaultRefFormat={format}"),
                "init",
                "-q",
                "-b",
                "main",
            ])
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        let service = crate::repository::RepositoryService::system("git");
        let files = service
            .uses_files_ref_storage(root, &crate::process::CancellationToken::new())
            .unwrap();
        if format == "reftable" && files {
            // Git versions predating reftable ignore init.defaultRefFormat.
            continue;
        }
        assert_eq!(files, format == "files");

        git_output(root, &["config", "user.name", "Test"]);
        git_output(root, &["config", "user.email", "test@example.invalid"]);
        git_output(root, &["commit", "--allow-empty", "-m", "initial"]);
        git_output(root, &["worktree", "add", "--detach", ".worktrees/feature"]);
        let checkout = root.join(".worktrees/feature");
        let head = git_output(&checkout, &["rev-parse", "HEAD"]);
        if format == "reftable" {
            // Only its log may know some commits, and nothing here reads it.
            let removal = PreparedWorktreeRemoval::prepare(root.into(), "feature").unwrap();
            for error in [
                removal.ensure_removable(in_a_minute()).unwrap_err(),
                removal
                    .remove(Instant::now() + Duration::from_secs(60), || Ok(()))
                    .unwrap_err(),
            ] {
                assert!(error.contains("reftable"), "{error}");
            }
            assert!(checkout.exists());
            continue;
        }
        PreparedWorktreeRemoval::prepare(root.into(), "feature")
            .unwrap()
            .remove(Instant::now() + Duration::from_secs(60), || {
                let attempt = std::process::Command::new("git")
                    .current_dir(&checkout)
                    .args(["commit", "--allow-empty", "-m", "detached commit"])
                    .output()
                    .unwrap();
                assert!(!attempt.status.success(), "{format}: detached HEAD moved");
                assert_eq!(git_output(&checkout, &["rev-parse", "HEAD"]), head);
                Ok(())
            })
            .unwrap();
        assert!(!checkout.exists());

        git_output(root, &["worktree", "add", "--detach", ".worktrees/feature"]);
        git_output(
            &checkout,
            &["commit", "--allow-empty", "-m", "detached tip"],
        );
        let tip = git_output(&checkout, &["rev-parse", "HEAD"]);
        let oid = std::str::from_utf8(&tip).unwrap().trim_end();
        git_output(root, &["branch", "holds-detached-tip", oid]);

        PreparedWorktreeRemoval::prepare(root.into(), "feature")
            .unwrap()
            .remove(Instant::now() + Duration::from_secs(60), || {
                // Git in a different checkout can delete the last branch
                // after the reachability check, even with HEAD locked.
                git_output(root, &["branch", "-D", "holds-detached-tip"]);
                assert_eq!(git_output(&checkout, &["rev-parse", "HEAD"]), tip);
                Ok(())
            })
            .unwrap();
        assert!(!checkout.exists());
        assert_eq!(
            git_output(
                root,
                &[
                    "rev-parse",
                    &format!("{}{oid}", crate::repository::REMOVED_WORKTREE_HEADS)
                ]
            ),
            tip,
            "{format}: detached tip must be reachable from a shared ref"
        );
    }
}

#[test]
fn git_operations_and_worktrees_target_the_daemon_directory() {
    let Some(_git_fixture) = crate::repository::isolated_git_test(concat!(
        module_path!(),
        "::git_operations_and_worktrees_target_the_daemon_directory"
    )) else {
        return;
    };
    let directory = crate::repository::retained_managed_fixture_directory();
    let root = directory.path().to_owned();
    let run = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.name", "Test"]);
    run(&["config", "user.email", "test@example.invalid"]);
    std::fs::write(root.join("-option"), "initial\n").unwrap();
    let invoke = |operation| match operation {
        GitOperation::RemoveWorktree { ref name } => {
            assert!(
                execute(Operation::Git {
                    root: root.clone(),
                    operation: operation.clone(),
                })
                .unwrap_err()
                .contains("requires daemon admission")
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            PreparedWorktreeRemoval::prepare(root.clone(), name)?.remove(deadline, || Ok(()))
        }
        operation => execute(Operation::Git {
            root: root.clone(),
            operation,
        }),
    };
    invoke(GitOperation::Stage {
        paths: vec!["-option".into()],
    })
    .unwrap();
    invoke(GitOperation::Commit {
        message: "initial".into(),
    })
    .unwrap();
    std::fs::write(root.join("-option"), "changed\n").unwrap();
    assert!(
        matches!(invoke(GitOperation::Diff {staged:false}).unwrap(),Reply::Text(text) if text.contains("+changed"))
    );
    // A submodule's own patch would be made by the program its repository names.
    let ran = directory.path().join(".git/ran");
    run(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        root.to_str().unwrap(),
        "module",
    ]);
    run(&["config", "diff.submodule", "diff"]);
    let external = format!("touch '{}'; :", ran.display());
    run(&["-C", "module", "config", "diff.external", &external]);
    std::fs::write(root.join("module/-option"), "elsewhere\n").unwrap();
    assert!(
        matches!(invoke(GitOperation::Diff {staged:false}).unwrap(),Reply::Text(text) if text.contains("-dirty"))
    );
    assert!(!ran.exists());
    run(&["diff"]);
    assert!(
        ran.exists(),
        "the setting runs a program where it is followed"
    );
    run(&["rm", "-qf", "--cached", "module", ".gitmodules"]);
    run(&["config", "--unset", "diff.submodule"]);
    std::fs::remove_file(root.join(".gitmodules")).unwrap();
    std::fs::remove_dir_all(root.join("module")).unwrap();
    std::fs::remove_dir_all(root.join(".git/modules")).unwrap();
    std::fs::write(root.join(".gitignore"), "!/.worktrees/\n").unwrap();
    assert!(
        invoke(GitOperation::CreateWorktree {
            name: "conflict".into(),
            branch: "feature/conflict".into(),
        })
        .is_err()
    );
    assert!(!root.join(".worktrees/conflict").exists());
    assert_eq!(
        std::fs::read(root.join(".gitignore")).unwrap(),
        b"!/.worktrees/\n"
    );
    std::fs::remove_file(root.join(".gitignore")).unwrap();
    invoke(GitOperation::CreateWorktree {
        name: "dev".into(),
        branch: "feature/dev".into(),
    })
    .unwrap();
    assert!(root.join(".worktrees/dev/-option").exists());
    assert_eq!(
        std::fs::read_to_string(root.join(".git/info/exclude"))
            .unwrap()
            .lines()
            .filter(|line| *line == "/.worktrees/")
            .count(),
        1,
    );
    assert!(
        !std::fs::read_to_string(root.join(".gitignore"))
            .unwrap_or_default()
            .contains(".worktrees")
    );
    std::fs::write(root.join(".worktrees/dev/untracked"), "keep").unwrap();
    let check = |name: &str| match invoke(GitOperation::CheckWorktreeRemoval { name: name.into() })
    {
        Ok(Reply::Text(refusal)) => refusal,
        other => panic!("{other:?}"),
    };
    let refusal = check("dev");
    assert!(refusal.contains("uncommitted or untracked"), "{refusal}");
    // Hiding untracked files from status hides them from Git's own check,
    // which would then delete them; the device still counts them.
    run(&["config", "status.showUntrackedFiles", "no"]);
    assert!(!check("dev").is_empty());
    assert!(invoke(GitOperation::RemoveWorktree { name: "dev".into() }).is_err());
    assert!(root.join(".worktrees/dev/untracked").exists());
    run(&["config", "--unset", "status.showUntrackedFiles"]);
    std::fs::remove_file(root.join(".worktrees/dev/untracked")).unwrap();
    // The check changes nothing.
    assert_eq!(check("dev"), "");
    assert!(root.join(".worktrees/dev").is_dir());
    assert_eq!(check("missing"), WORKTREE_CHANGED);
    invoke(GitOperation::RemoveWorktree { name: "dev".into() }).unwrap();
    assert!(!root.join(".worktrees/dev").exists());
    // A detached worktree whose HEAD alone holds a commit is kept; once
    // a branch holds that commit it is removed.
    invoke(GitOperation::CreateWorktree {
        name: "detached".into(),
        branch: "feature/detached".into(),
    })
    .unwrap();
    let detached = root.join(".worktrees/detached");
    let run_in = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&detached)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run_in(&["switch", "--detach"]);
    run_in(&["commit", "--allow-empty", "-m", "detached only"]);
    let refusal = check("detached");
    assert!(refusal.contains("1 commit on no branch"), "{refusal}");
    let refusal = invoke(GitOperation::RemoveWorktree {
        name: "detached".into(),
    })
    .unwrap_err();
    assert!(refusal.contains("1 commit on no branch"), "{refusal}");
    assert!(detached.is_dir());
    run_in(&["branch", "rescue"]);
    invoke(GitOperation::RemoveWorktree {
        name: "detached".into(),
    })
    .unwrap();
    assert!(!detached.exists());
    // Git removes a worktree with a checked-out submodule only with
    // --force, so the device says so before anything closes; one never
    // checked out there is removed as Git would remove it.
    invoke(GitOperation::CreateWorktree {
        name: "modules".into(),
        branch: "feature/modules".into(),
    })
    .unwrap();
    let modules = root.join(".worktrees/modules");
    let head = String::from_utf8(git_output(&modules, &["rev-parse", "HEAD"])).unwrap();
    git_output(
        &modules,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},vendored", head.trim()),
        ],
    );
    std::fs::write(
        modules.join(".gitmodules"),
        "[submodule \"vendored\"]\n\tpath = vendored\n\turl = ./vendored\n",
    )
    .unwrap();
    git_output(&modules, &["add", ".gitmodules"]);
    git_output(
        &modules,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "-m",
            "gitlink",
        ],
    );
    // Checking out a worktree leaves a submodule's directory empty.
    std::fs::create_dir(modules.join("vendored")).unwrap();
    assert_eq!(check("modules"), "");
    git_output(&modules.join("vendored"), &["init", "-q"]);
    let refusal = check("modules");
    assert!(refusal.contains("checked-out submodules"), "{refusal}");
    assert!(
        invoke(GitOperation::RemoveWorktree {
            name: "modules".into()
        })
        .is_err()
    );
    assert!(modules.join("vendored/.git").is_dir());
    std::fs::remove_dir_all(modules.join("vendored/.git")).unwrap();
    invoke(GitOperation::RemoveWorktree {
        name: "modules".into(),
    })
    .unwrap();
    assert!(!modules.exists());
    // The remote project can itself be an external linked checkout.
    // Remove the prior rule so this exercises its real policy write.
    let linked_directory = crate::repository::retained_managed_fixture_directory();
    let linked = linked_directory.path().join("checkout");
    run(&[
        "worktree",
        "add",
        "--detach",
        linked.to_str().unwrap(),
        "HEAD",
    ]);
    std::fs::write(root.join(".git/info/exclude"), b"").unwrap();
    execute(Operation::Git {
        root: linked.clone(),
        operation: GitOperation::CreateWorktree {
            name: "nested".into(),
            branch: "feature/nested".into(),
        },
    })
    .unwrap();
    assert!(linked.join(".worktrees/nested/-option").exists());
    assert_eq!(
        std::fs::read(root.join(".git/info/exclude")).unwrap(),
        b"/.worktrees/\n"
    );
    assert!(
        matches!(execute(Operation::Git { root: linked, operation: GitOperation::Status }).unwrap(), Reply::Text(text) if !text.contains(".worktrees"))
    );
    assert!(
        invoke(GitOperation::CreateWorktree {
            name: "../escape".into(),
            branch: "escape".into()
        })
        .is_err()
    );
}
#[test]
fn remote_save_preserves_shared_file_ownership_and_access_mode() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("shared.txt");
    std::fs::write(&path, "before\n").unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let Some(group) = crate::fs_safety::acl_fixture::shared_group(&file) else {
        return;
    };
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660)).unwrap();
    let before = file.metadata().unwrap();
    let reply = execute(Operation::Write {
        root: directory.path().into(),
        path: "shared.txt".into(),
        expected: "before\n".into(),
        content: "after\n".into(),
    })
    .unwrap();
    assert!(matches!(reply, Reply::Saved));
    let after = std::fs::metadata(&path).unwrap();
    assert_eq!((after.uid(), after.gid()), (before.uid(), group));
    assert_eq!(after.mode() & 0o777, before.mode() & 0o777);
    assert_eq!(std::fs::read(&path).unwrap(), b"after\n");
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn concurrent_device_saves_conflict_instead_of_overwriting() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("file"), "old").unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let threads = ["first", "second"].map(|content| {
        let barrier = barrier.clone();
        let root = directory.path().to_owned();
        std::thread::spawn(move || {
            barrier.wait();
            execute(Operation::Write {
                root,
                path: "file".into(),
                expected: "old".into(),
                content: content.into(),
            })
        })
    });
    barrier.wait();
    assert_eq!(
        threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .filter(Result::is_ok)
            .count(),
        1
    );
}
#[test]
fn device_save_preserves_permissions_under_restrictive_umask() {
    const CHILD: &str = "CAGENTS_TEST_REMOTE_SAVE_UMASK";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "device_service::tests::device_save_preserves_permissions_under_restrictive_umask",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated save test failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    // umask is process-wide: change it only in this isolated test process.
    unsafe { libc::umask(0o077) };
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("file");
    for mode in [0o755, 0o664, 0o4755, 0o2755] {
        std::fs::write(&path, "before").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        let original_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        #[cfg(target_os = "linux")]
        assert_eq!(original_mode, mode);
        #[cfg(target_os = "macos")]
        assert_eq!(original_mode & 0o777, mode & 0o777);
        execute(Operation::Write {
            root: directory.path().to_owned(),
            path: "file".into(),
            expected: "before".into(),
            content: "after".into(),
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            original_mode
        );
    }
}

// The fixture writes Linux's POSIX ACL extended attribute.
#[cfg(target_os = "linux")]
#[test]
fn device_save_preserves_access_acl() {
    use std::os::fd::AsRawFd;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("file");
    std::fs::write(&path, "before").unwrap();
    let original = std::fs::File::open(&path).unwrap();
    // Linux POSIX ACL xattr v2: a named user can read, while the
    // owning group cannot. Mode bits alone cannot express these rules.
    let mut acl = 2_u32.to_le_bytes().to_vec();
    for (tag, permissions, id) in [
        (0x01_u16, 6_u16, u32::MAX),
        (0x02, 4, 12_345),
        (0x04, 0, u32::MAX),
        (0x10, 4, u32::MAX),
        (0x20, 0, u32::MAX),
    ] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&permissions.to_le_bytes());
        acl.extend_from_slice(&id.to_le_bytes());
    }
    let attribute = c"system.posix_acl_access";
    let result = unsafe {
        libc::fsetxattr(
            original.as_raw_fd(),
            attribute.as_ptr(),
            acl.as_ptr().cast(),
            acl.len(),
            0,
        )
    };
    if result == -1 {
        let error = std::io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EINVAL)) {
            return; // The fixture filesystem does not support POSIX ACLs.
        }
        panic!("could not set fixture access ACL: {error}");
    }
    execute(Operation::Write {
        root: directory.path().to_owned(),
        path: "file".into(),
        expected: "before".into(),
        content: "after".into(),
    })
    .unwrap();
    let replacement = std::fs::File::open(&path).unwrap();
    let mut restored = vec![0_u8; acl.len()];
    let length = unsafe {
        libc::fgetxattr(
            replacement.as_raw_fd(),
            attribute.as_ptr(),
            restored.as_mut_ptr().cast(),
            restored.len(),
        )
    };
    assert_eq!(length, acl.len() as libc::ssize_t);
    assert_eq!(restored, acl);
}

#[test]
fn a_device_save_retains_the_folder_selected_for_its_lock() {
    use std::os::unix::fs::symlink;
    use std::path::Path;

    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join("original/project");
    let elsewhere = directory.path().join("elsewhere/project");
    for (root, text) in [(&original, "first"), (&elsewhere, "second")] {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("draft.txt"), text).unwrap();
    }
    let alias = directory.path().join("alias");
    symlink("original", &alias).unwrap();
    let path = Path::new("draft.txt");
    assert!(
        editor_write_root(&alias).is_err(),
        "a final symlink is refused"
    );
    let (selected, canonical) = editor_write_root(&alias.join("project")).unwrap();
    let (_, direct) = editor_write_root(&original).unwrap();
    assert_eq!(canonical, direct, "both callers use the same save lock");

    std::fs::remove_file(&alias).unwrap();
    symlink("elsewhere", &alias).unwrap();
    let lock = mutation_lock(canonical.join(path));
    let _guard = lock.lock().unwrap();
    verify_editor_write_root(&selected, &canonical).unwrap();
    let (_, revision) = read_editor_text(&selected, path).unwrap();
    crate::repository::editor_file::publish_replacement(
        &selected,
        path,
        b"saved".as_slice(),
        || verify_editor_text(&selected, path, "first", Some(revision)),
        crate::fs_safety::sync_directory,
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(original.join(path)).unwrap(),
        "saved"
    );
    assert_eq!(
        std::fs::read_to_string(elsewhere.join(path)).unwrap(),
        "second"
    );
}

#[test]
fn a_save_refuses_a_root_moved_outside_its_lock_path() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join("original");
    let moved = directory.path().join("moved");
    std::fs::create_dir(&original).unwrap();
    let (selected, canonical) = editor_write_root(&original).unwrap();
    std::fs::rename(&original, &moved).unwrap();
    // Even an alias to the same directory now names a different lock.
    symlink(&moved, &original).unwrap();
    assert!(verify_editor_write_root(&selected, &canonical).is_err());
}

#[test]
fn published_save_reports_unconfirmed_durability_and_accepts_the_new_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("file");
    std::fs::write(&path, "before").unwrap();
    let reply = write_with_sync(
        directory.path(),
        std::path::Path::new("file"),
        "before",
        "after",
        |_| {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
            Err(std::io::Error::other("injected directory sync failure"))
        },
    )
    .unwrap();
    assert_eq!(
        reply,
        Reply::SavedUnconfirmed {
            error: "injected directory sync failure".into(),
        }
    );
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    assert_eq!(
        execute(Operation::Write {
            root: directory.path().to_owned(),
            path: "file".into(),
            expected: "after".into(),
            content: "next edit".into(),
        })
        .unwrap(),
        Reply::Saved,
    );
}

#[test]
fn conflicting_save_does_not_publish_or_sync_the_directory() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("file");
    std::fs::write(&path, "current").unwrap();
    assert!(
        write_with_sync(
            directory.path(),
            std::path::Path::new("file"),
            "stale",
            "overwrite",
            |_| panic!("a refused save must not reach the directory sync"),
        )
        .is_err()
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "current");
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn writes_remote_file_and_refuses_conflicts_and_escape() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    std::fs::write(root.join("file"), "before").unwrap();
    assert_eq!(
        execute(Operation::Write {
            root: root.clone(),
            path: "file".into(),
            expected: "before".into(),
            content: "after".into()
        })
        .unwrap(),
        Reply::Saved
    );
    assert_eq!(std::fs::read_to_string(root.join("file")).unwrap(), "after");
    assert!(
        execute(Operation::Write {
            root: root.clone(),
            path: "file".into(),
            expected: "before".into(),
            content: "stale".into()
        })
        .is_err()
    );
    assert!(
        execute(Operation::Read {
            root: root.clone(),
            path: "../file".into()
        })
        .is_err()
    );
    std::os::unix::fs::symlink("/etc/passwd", root.join("link")).unwrap();
    assert!(
        execute(Operation::Read {
            root,
            path: "link".into()
        })
        .is_err()
    );
}

/// A device's repository is read as any other: with the shared settings, and
/// a bare one only when it is what was opened.
#[cfg(feature = "host")]
#[test]
fn repository_reads_carry_the_shared_settings() {
    use cagents_repository::git_read;
    let directory = crate::test_fixture::tempdir().unwrap();
    let settings = |root: &Path| {
        let command = git_read_command(root);
        let last = |setting: &str| {
            command
                .arguments
                .iter()
                .rev()
                .filter_map(|argument| argument.to_str())
                .find(|argument| argument.starts_with(setting))
                .unwrap_or_else(|| panic!("no {setting} in {:?}", command.arguments))
                .to_owned()
        };
        assert_eq!(command.timeout, Some(DEVICE_GIT_TIMEOUT));
        assert_eq!(last("core.fsmonitor="), git_read::NO_MONITOR);
        last("safe.bareRepository=")
    };
    assert_eq!(
        settings(directory.path()),
        git_read::NO_FOUND_BARE_REPOSITORY
    );
    let bare = directory.path().join("bare.git");
    crate::repository::test_fixture::git::git(directory.path(), &["init", "--bare", "bare.git"]);
    assert_eq!(settings(&bare), git_read::bare_repositories(&bare));
    assert_ne!(settings(&bare), git_read::NO_FOUND_BARE_REPOSITORY);
}

/// `daemon upgrade` works only in an installation on Linux; elsewhere the
/// command's own service has to be started in place of the older one.
#[test]
fn an_older_service_is_updated_by_the_command_that_can() {
    let terminal = "in a terminal outside cagents";
    assert_eq!(
        update_command(true, terminal),
        "Run `cagents daemon upgrade` in a terminal outside cagents to update it."
    );
    assert_eq!(
        update_command(false, terminal),
        "Run `cagents daemon restart` in a terminal outside cagents to update it. It asks \
         before it ends open chats and terminals."
    );
    assert_eq!(
        older_service(Some("studio"), "It is older."),
        "It is older. Run `cagents device update studio`."
    );
    // A test is a development build, for which no command is known.
    assert_eq!(older_service(None, "It is older."), "It is older.");
    assert_eq!(older_service_on_phone("It is older."), "It is older.");
    assert_eq!(
        device_outdated(None, "can't list branches"),
        "This computer's cagents service is older than this window and can't list branches."
    );
}
