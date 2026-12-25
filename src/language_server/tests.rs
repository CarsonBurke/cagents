use super::*;

use std::os::{fd::OwnedFd, unix::net::UnixStream};

const QUICK: Limits = Limits {
    request: Duration::from_secs(10),
    silence: Duration::from_secs(600),
    check: Duration::from_millis(10),
    grace: Duration::from_millis(50),
    termination: Duration::from_secs(10),
};

/// Serves `sh -c script` in `root` on a thread of its own, past
/// [`Reply::Ready`]. Returns the window's end and the thread.
fn window(
    script: &str,
    root: &Path,
    limits: Limits,
) -> (BufReader<UnixStream>, thread::JoinHandle<io::Result<u8>>) {
    let (mut window, helper) = UnixStream::pair().unwrap();
    window
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let output = File::from(OwnedFd::from(helper.try_clone().unwrap()));
    let input = File::from(OwnedFd::from(helper));
    let served =
        thread::spawn(move || serve_on(input, output, || Some("/usr/bin:/bin".into()), limits));
    let mut request = serde_json::to_vec(&Request::Serve {
        command: vec!["sh".into(), "-c".into(), script.into()],
        root: root.to_owned(),
    })
    .unwrap();
    request.push(b'\n');
    window.write_all(&request).unwrap();
    let mut window = BufReader::new(window);
    let mut line = String::new();
    window.read_line(&mut line).unwrap();
    let answer = line.strip_prefix(MARKER).expect("a marked reply");
    assert_eq!(serde_json::from_str::<Reply>(answer).unwrap(), Reply::Ready);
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
    assert_eq!(served.join().unwrap().unwrap(), 0);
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
    assert_eq!(served.join().unwrap().unwrap(), 0);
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
