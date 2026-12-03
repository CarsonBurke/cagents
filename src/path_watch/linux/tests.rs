use super::*;
use notify::event::{AccessKind, AccessMode};
use std::{fs, os::unix::fs::symlink, sync::mpsc, time::Duration};

fn watcher<W: Watcher>(kinds: EventKindMask) -> (W, mpsc::Receiver<Event>) {
    let (sender, receiver) = mpsc::channel();
    let watcher = W::new(
        move |result: Result<Event>| {
            if let Ok(event) = result {
                let _ = sender.send(event);
            }
        },
        Config::default().with_event_kinds(kinds),
    )
    .unwrap();
    (watcher, receiver)
}

// Wait for a file's creation. Events from earlier filesystem operations
// remain ahead of this marker in the subscriber's native event stream.
fn created(receiver: &mpsc::Receiver<Event>, marker: &Path) -> Vec<Event> {
    let mut earlier = Vec::new();
    loop {
        let event = receiver.recv_timeout(Duration::from_secs(3)).unwrap();
        if event.kind.is_create() && event.paths.iter().any(|path| path == marker) {
            return earlier;
        }
        earlier.push(event);
    }
}

#[test]
fn overlapping_subscribers_keep_their_depth_and_event_kinds() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let child = root.join("refs");
    fs::create_dir(&child).unwrap();
    let (mut core, core_events) = watcher::<PathWatcher>(EventKindMask::CORE);
    let (mut parent, parent_events) =
        watcher::<PathWatcher>(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE);
    let (mut nested, nested_events) = watcher::<PathWatcher>(EventKindMask::CORE);
    core.watch(root, RecursiveMode::NonRecursive).unwrap();
    parent.watch(root, RecursiveMode::NonRecursive).unwrap();
    nested.watch(&child, RecursiveMode::NonRecursive).unwrap();

    let branch = child.join("branch");
    fs::write(&branch, "commit").unwrap();
    created(&nested_events, &branch);
    let written = root.join("settings");
    fs::write(&written, "value").unwrap();
    let marker = root.join("marker");
    fs::write(&marker, "").unwrap();
    let parent_changes = created(&parent_events, &marker);
    let core_events = created(&core_events, &marker);
    let closed = EventKind::Access(AccessKind::Close(AccessMode::Write));
    assert!(
        !parent_changes
            .iter()
            .any(|event| event.paths.contains(&branch))
    );
    assert!(
        parent_changes
            .iter()
            .any(|event| { event.kind == closed && event.paths.contains(&written) })
    );
    assert!(
        !core_events
            .iter()
            .any(|event| event.kind == closed || event.paths.contains(&branch))
    );

    drop(core);
    let next_branch = child.join("new-branch");
    fs::write(&next_branch, "commit").unwrap();
    created(&nested_events, &next_branch);
    let next_marker = root.join("next-marker");
    fs::write(&next_marker, "").unwrap();
    created(&parent_events, &next_marker);
}

#[test]
fn moving_an_ancestor_notifies_the_subscriber_of_a_nested_root() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().join("repository");
    let outer = base.join("worktree");
    let deep = outer.join("metadata");
    fs::create_dir_all(&deep).unwrap();
    let (mut parent, _) = watcher::<PathWatcher>(EventKindMask::CORE);
    parent.watch(&base, RecursiveMode::NonRecursive).unwrap();
    parent.watch(&outer, RecursiveMode::NonRecursive).unwrap();
    let (send, receive) = mpsc::channel();
    let mut nested = PathWatcher::new(
        move |event| {
            let _ = send.send(event);
        },
        Config::default().with_event_kinds(EventKindMask::CORE),
    )
    .unwrap();
    nested.watch(&deep, RecursiveMode::NonRecursive).unwrap();

    let moved = fixture.path().join("moved");
    fs::rename(&outer, &moved).unwrap();
    let error = receive
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .unwrap_err();
    assert!(matches!(error.kind, ErrorKind::WatchNotFound));
    assert_eq!(error.paths, [deep.clone()]);

    // Notify dispatches callbacks before retiring the departed watches.
    // Restoring the inode while its old watch is live queues another move.
    // Query the native event loop after its removal pass before restoring it.
    let watched = parent
        .service
        .native
        .lock()
        .unwrap()
        .watched_paths()
        .unwrap();
    assert!(watched.iter().any(|watch| watch.path == base));
    assert!(watched.iter().all(|watch| !watch.path.starts_with(&outer)));
    fs::rename(moved, outer).unwrap();
    nested.watch(&deep, RecursiveMode::NonRecursive).unwrap();
    let file = deep.join("ref");
    fs::write(&file, "commit").unwrap();
    loop {
        let event = receive
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        if event.kind.is_create() {
            assert_eq!(event.paths, [file]);
            break;
        }
    }
}

#[test]
fn rebinding_a_shared_path_signals_its_other_subscriber() {
    let fixture = tempfile::tempdir().unwrap();
    let original = fixture.path().join("original");
    let replacement = fixture.path().join("replacement");
    fs::create_dir(&original).unwrap();
    fs::create_dir(&replacement).unwrap();
    let root = fixture.path().join("current");
    let next = fixture.path().join("next");
    symlink(&original, &root).unwrap();
    symlink(&replacement, &next).unwrap();
    let (mut first, first_events) = watcher::<PathWatcher>(EventKindMask::CORE);
    let (mut second, second_events) = watcher::<PathWatcher>(EventKindMask::CORE);
    first.watch(&root, RecursiveMode::NonRecursive).unwrap();
    second.watch(&root, RecursiveMode::NonRecursive).unwrap();

    // The old inode remains in place. It has no move event of its own to
    // warn the second subscriber that the path now points elsewhere.
    fs::rename(&next, &root).unwrap();
    first.watch(&root, RecursiveMode::NonRecursive).unwrap();
    let recovery = second_events.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(recovery.need_rescan());

    let marker = root.join("active");
    fs::write(&marker, "").unwrap();
    created(&first_events, &marker);
    created(&second_events, &marker);
    first.unwatch(&root).unwrap();
    let marker = root.join("still-watched");
    fs::write(&marker, "").unwrap();
    created(&second_events, &marker);
}

#[test]
fn unlinking_a_watched_symlink_invalidates_nested_coverage() {
    let fixture = tempfile::tempdir().unwrap();
    let target = fixture.path().join("target");
    fs::create_dir_all(target.join("metadata")).unwrap();
    let link = fixture.path().join("link");
    let nested = link.join("metadata");
    symlink(&target, &link).unwrap();
    let (mut base, _) = watcher::<PathWatcher>(EventKindMask::CORE);
    base.watch(fixture.path(), RecursiveMode::NonRecursive)
        .unwrap();
    base.watch(&link, RecursiveMode::NonRecursive).unwrap();
    let (send, receive) = mpsc::channel();
    let mut watcher = PathWatcher::new(
        move |event| {
            let _ = send.send(event);
        },
        Config::default().with_event_kinds(EventKindMask::CORE),
    )
    .unwrap();
    watcher.watch(&nested, RecursiveMode::NonRecursive).unwrap();

    fs::remove_file(link).unwrap();
    let error = receive
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .unwrap_err();
    assert!(matches!(error.kind, ErrorKind::WatchNotFound));
    assert_eq!(error.paths, [nested]);
}

fn native_instances(paths: &[PathBuf]) -> usize {
    let inodes = paths
        .iter()
        .map(|path| fs::metadata(path).unwrap().ino())
        .collect::<HashSet<_>>();
    fs::read_dir("/proc/self/fdinfo")
        .unwrap()
        .flatten()
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .filter(|info| {
            info.lines().any(|line| {
                line.starts_with("inotify ")
                    && line.split_whitespace().any(|field| {
                        field
                            .strip_prefix("ino:")
                            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                            .is_some_and(|inode| inodes.contains(&inode))
                    })
            })
        })
        .count()
}

fn process_watch_plan<W: Watcher>(root: &Path) -> (Vec<W>, Vec<PathBuf>) {
    let mut owners = Vec::new();
    let mut paths = Vec::new();
    for (directory, mode, kinds) in [
        (
            "documents",
            RecursiveMode::NonRecursive,
            EventKindMask::CORE | EventKindMask::ACCESS_CLOSE,
        ),
        (
            "preferences",
            RecursiveMode::NonRecursive,
            EventKindMask::CREATE | EventKindMask::REMOVE | EventKindMask::ALL_MODIFY,
        ),
        ("update", RecursiveMode::NonRecursive, EventKindMask::CORE),
        (
            "mailbox",
            RecursiveMode::NonRecursive,
            EventKindMask::CORE - EventKindMask::MODIFY_META,
        ),
    ] {
        let root = root.join(directory);
        fs::create_dir_all(&root).unwrap();
        let (mut watcher, events) = watcher::<W>(kinds);
        watcher.watch(&root, mode).unwrap();
        let marker = root.join("entry");
        fs::write(&marker, "contents").unwrap();
        created(&events, &marker);
        owners.push(watcher);
        paths.push(root);
    }
    (owners, paths)
}

#[test]
fn small_subscriptions_share_a_queue_separate_from_git() {
    let fixture = tempfile::tempdir().unwrap();
    let refs = fixture.path().join("git-refs");
    fs::create_dir(&refs).unwrap();
    let (mut git, git_events) = watcher::<RecommendedWatcher>(EventKindMask::CORE);
    git.watch(&refs, RecursiveMode::Recursive).unwrap();
    let (mut direct, _) = watcher::<PathWatcher>(EventKindMask::CORE);
    assert!(direct.watch(&refs, RecursiveMode::Recursive).is_err());

    let (baseline, mut baseline_paths) =
        process_watch_plan::<RecommendedWatcher>(&fixture.path().join("separate"));
    let (shared, mut shared_paths) =
        process_watch_plan::<PathWatcher>(&fixture.path().join("shared"));
    baseline_paths.push(refs.clone());
    shared_paths.push(refs.clone());
    assert_eq!(native_instances(&baseline_paths), baseline.len() + 1);
    assert_eq!(native_instances(&shared_paths), 2);
    drop(shared);
    assert_eq!(native_instances(&shared_paths), 1);
    let marker = refs.join("new-ref");
    fs::write(&marker, "commit").unwrap();
    created(&git_events, &marker);
}
