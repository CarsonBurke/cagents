use super::*;

use std::os::{fd::OwnedFd, unix::net::UnixStream};

const QUICK: Limits = Limits {
    request: Duration::from_secs(10),
    silence: Duration::from_secs(600),
    stalled: Duration::from_secs(600),
    check: Duration::from_millis(10),
    grace: Duration::from_millis(50),
    last_output: Duration::from_secs(10),
    termination: Duration::from_secs(10),
};

/// What a login shell that answered gives.
fn path() -> Resolved {
    Resolved {
        path: Some("/usr/bin:/bin".into()),
        login: true,
    }
}

type Window = BufReader<UnixStream>;
type Served = thread::JoinHandle<io::Result<u8>>;

fn read_reply(window: &mut Window) -> Reply {
    let mut line = String::new();
    window.read_line(&mut line).unwrap();
    serde_json::from_str(line.strip_prefix(MARKER).expect("a marked reply")).unwrap()
}

/// Sends `request` to a helper on a thread of its own, once it listens.
/// Returns the window's end, the thread and the answer.
fn ask(
    request: &Request,
    search_path: impl FnOnce() -> Resolved + Send + 'static,
    limits: Limits,
) -> (Window, Served, Reply) {
    let (window, helper) = UnixStream::pair().unwrap();
    window
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let output = File::from(OwnedFd::from(helper.try_clone().unwrap()));
    let input = File::from(OwnedFd::from(helper));
    let served = thread::spawn(move || serve_on(input, output, search_path, limits));
    let mut window = BufReader::new(window);
    assert_eq!(read_reply(&mut window), Reply::Listening);
    let mut line = serde_json::to_vec(request).unwrap();
    line.push(b'\n');
    window.get_mut().write_all(&line).unwrap();
    let answer = read_reply(&mut window);
    (window, served, answer)
}

/// Runs `sh -c script` in `root`.
fn window(script: &str, root: &Path, limits: Limits) -> (Window, Served) {
    let request = Request::Start {
        command: vec!["sh".into(), "-c".into(), script.into()],
        root: root.to_owned(),
    };
    let (window, served, answer) = ask(&request, path, limits);
    assert_eq!(answer, Reply::Ready);
    (window, served)
}

#[test]
fn a_silent_window_ends_the_server() {
    let root = tempfile::tempdir().unwrap();
    let limits = Limits {
        silence: Duration::from_millis(100),
        ..QUICK
    };
    // `window` stays open throughout: only the silence can end this.
    let (window, served) = window("exec sleep 600", root.path(), limits);
    assert_eq!(served.join().unwrap().unwrap(), WINDOW_SILENT_EXIT);
    drop(window);
}

#[test]
fn every_end_closes_the_servers_input_before_it_signals() {
    let limits = Limits {
        grace: Duration::from_secs(20),
        ..QUICK
    };
    let silent = Limits {
        silence: Duration::from_millis(100),
        ..limits
    };
    for (limits, code) in [(silent, WINDOW_SILENT_EXIT), (limits, ROOT_GONE_EXIT)] {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("project");
        fs::create_dir(&root).unwrap();
        let closed = parent.path().join("closed");
        let script = format!("cat >/dev/null; touch '{}'", closed.display());
        // `window` stays open: the helper itself has to close the input.
        let (window, served) = window(&script, &root, limits);
        if code == ROOT_GONE_EXIT {
            fs::rename(&root, parent.path().join("moved")).unwrap();
        }
        assert_eq!(served.join().unwrap().unwrap(), code);
        assert!(closed.exists(), "{code}: the input stayed open");
        drop(window);
    }
}

#[test]
fn input_is_closed_even_while_the_server_does_not_read_it() {
    let (reader, writer) = crate::descriptor::pipe(false).unwrap();
    let (chunks, queued) = crossbeam_channel::bounded(1);
    let (stop, stopped) = crossbeam_channel::bounded::<Infallible>(0);
    // More than a pipe holds, so the write blocks for as long as it may.
    chunks.send(vec![0; 4 * 1024 * 1024]).unwrap();
    let writing = thread::spawn(move || write_input(ChildStdin::from(writer), &queued, &stopped));
    let mut first = [0; 1];
    let mut reader = File::from(reader);
    reader.read_exact(&mut first).unwrap();
    drop(stop);
    writing.join().unwrap().unwrap();
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).unwrap();
    assert!(rest.len() < 4 * 1024 * 1024 - 1, "everything was written");
}

#[test]
fn a_program_a_silent_login_shell_may_know_is_not_called_missing() {
    let root = tempfile::tempdir().unwrap();
    let request = Request::Start {
        command: vec!["cagents-fixture-server".into()],
        root: root.path().to_owned(),
    };
    let (_window, served, answer) = ask(&request, path, QUICK);
    assert!(matches!(answer, Reply::Missing { .. }), "{answer:?}");
    served.join().unwrap().unwrap();
    let silent = || Resolved {
        login: false,
        ..path()
    };
    let (_window, served, answer) = ask(&request, silent, QUICK);
    assert!(matches!(answer, Reply::Refused { .. }), "{answer:?}");
    served.join().unwrap().unwrap();
}

#[test]
fn a_replaced_project_folder_ends_the_server() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("project");
    fs::create_dir(&root).unwrap();
    let (window, served) = window("exec sleep 600", &root, QUICK);
    fs::rename(&root, parent.path().join("moved")).unwrap();
    fs::create_dir(&root).unwrap();
    assert_eq!(served.join().unwrap().unwrap(), ROOT_GONE_EXIT);
    drop(window);
}

#[test]
fn a_server_that_exits_passes_on_its_last_output_and_code() {
    let root = tempfile::tempdir().unwrap();
    let limits = Limits {
        grace: Duration::from_secs(10),
        ..QUICK
    };
    let (mut window, served) = window("printf last; exit 7", root.path(), limits);
    let mut output = [0; 4];
    window.read_exact(&mut output).unwrap();
    assert_eq!(&output, b"last");
    assert_eq!(served.join().unwrap().unwrap(), 7);
}

#[test]
fn a_servers_own_code_is_never_taken_for_another_ending() {
    assert_eq!(server_exit(Some(0)), 0);
    assert_eq!(server_exit(Some(101)), 101);
    for code in [
        None,
        Some(255),
        Some(ROOT_GONE_EXIT.into()),
        Some(WINDOW_SILENT_EXIT.into()),
    ] {
        assert_eq!(server_exit(code), 1, "{code:?}");
    }
}

#[test]
fn looking_for_a_root_never_runs_the_login_shell() {
    let worktree = tempfile::tempdir().unwrap();
    let request = Request::FindRoot {
        worktree: worktree.path().to_owned(),
        path: "file.rs".into(),
        markers: Vec::new(),
    };
    let (_window, served, answer) = ask(&request, || panic!("the PATH was read"), QUICK);
    let root = worktree.path().canonicalize().unwrap();
    assert_eq!(
        answer,
        Reply::Root {
            worktree: root.clone(),
            root,
        }
    );
    assert_eq!(served.join().unwrap().unwrap(), 0);
}

#[test]
fn a_window_that_left_during_the_login_shell_starts_nothing() {
    let root = tempfile::tempdir().unwrap();
    let (window, helper) = UnixStream::pair().unwrap();
    let output = File::from(OwnedFd::from(helper.try_clone().unwrap()));
    let input = File::from(OwnedFd::from(helper));
    let request = Request::Start {
        command: vec!["touch".into(), "started".into()],
        root: root.path().to_owned(),
    };
    let mut line = serde_json::to_vec(&request).unwrap();
    line.push(b'\n');
    (&window).write_all(&line).unwrap();
    let leave = || {
        drop(window);
        path()
    };
    assert_eq!(serve_on(input, output, leave, QUICK).unwrap(), 0);
    assert!(!root.path().join("started").exists());
}

#[test]
fn a_server_slow_to_read_does_not_make_the_window_look_silent() {
    let limits = Limits {
        silence: Duration::ZERO,
        ..QUICK
    };
    let waiting = Waiting::new();
    let before = Instant::now()
        .checked_sub(Duration::from_millis(1))
        .unwrap();
    waiting.set(Wait::Window(before));
    assert!(waiting.expired(&limits).is_some());
    waiting.set(Wait::Server(before));
    assert!(waiting.expired(&limits).is_none());
    // But one that never reads again doesn't hide a window that is gone.
    let limits = Limits {
        stalled: Duration::ZERO,
        ..QUICK
    };
    assert!(waiting.expired(&limits).is_some());
}

#[test]
fn chunks_are_bounded_and_whole() {
    let bytes: Vec<u8> = (0..=u8::MAX).cycle().take(MAX_CHUNK + 1).collect();
    let mut wire = Vec::new();
    write_chunks(&mut wire, &bytes).unwrap();
    write_heartbeat(&mut wire).unwrap();
    let mut input = wire.as_slice();
    assert_eq!(read_chunk(&mut input).unwrap().unwrap(), bytes[..MAX_CHUNK]);
    assert_eq!(read_chunk(&mut input).unwrap().unwrap(), bytes[MAX_CHUNK..]);
    assert!(read_chunk(&mut input).unwrap().unwrap().is_empty());
    assert!(read_chunk(&mut input).unwrap().is_none());

    let oversized = u32::MAX.to_be_bytes();
    assert_eq!(
        read_chunk(&mut oversized.as_slice()).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    for cut in [2, 6] {
        assert_eq!(
            read_chunk(&mut &wire[..cut]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}

#[test]
fn a_root_is_only_looked_for_inside_the_worktree() {
    let worktree = tempfile::tempdir().unwrap();
    for path in ["", "../outside.rs", "src/../../outside.rs", "/etc/passwd"] {
        assert!(
            matches!(
                find_root(worktree.path(), Path::new(path), &[]),
                Reply::Refused { .. }
            ),
            "{path}"
        );
    }
    assert!(matches!(
        find_root(Path::new("relative"), Path::new("file.rs"), &[]),
        Reply::Refused { .. }
    ));
    let markers = vec![String::from("marker"); MAX_MARKERS + 1];
    assert!(matches!(
        find_root(worktree.path(), Path::new("file.rs"), &markers),
        Reply::Refused { .. }
    ));
    for marker in ["../marker", "/etc/passwd", "a/../../marker", ""] {
        assert!(
            matches!(
                find_root(worktree.path(), Path::new("file.rs"), &[marker.into()]),
                Reply::Refused { .. }
            ),
            "{marker:?}"
        );
    }
}
