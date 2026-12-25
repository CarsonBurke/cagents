use super::*;

use std::os::{fd::OwnedFd, unix::net::UnixStream};

const QUICK: Limits = Limits {
    request: Duration::from_secs(10),
    silence: Duration::from_secs(600),
    check: Duration::from_millis(10),
    grace: Duration::from_millis(50),
    termination: Duration::from_secs(10),
};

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
    search_path: impl FnOnce() -> Option<OsString> + Send + 'static,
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
    let (window, served, answer) = ask(&request, || Some("/usr/bin:/bin".into()), limits);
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
        Some("/usr/bin:/bin".into())
    };
    assert_eq!(serve_on(input, output, leave, QUICK).unwrap(), 0);
    assert!(!root.path().join("started").exists());
}

#[test]
fn a_server_slow_to_read_does_not_make_the_window_look_silent() {
    let waiting = Waiting::new();
    waiting.set(None);
    assert!(!waiting.longer_than(Duration::ZERO));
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
}
