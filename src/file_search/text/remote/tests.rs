use super::*;
use crate::terminal_ipc::MAX_FRAME_BYTES;
use std::fs;

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn buffers(files: &[(&str, &str)]) -> Buffers {
    files
        .iter()
        .map(|(path, text)| (PathBuf::from(path), (*text).to_owned()))
        .collect()
}

/// What the daemon answers, over the wire and back.
fn answer(request: &Request) -> Result<Reply, String> {
    let request = Request::decode(&request.encode()?)?;
    let reply = carry_out(&request, &CancellationToken::new())?;
    Reply::decode(&reply.encode()?)
}

/// What a window lists of the search of another computer's `root`.
fn there(root: &Path, query: &str, options: &Options, buffers: &Buffers) -> (Vec<Match>, Outcome) {
    let request = Request::new(root, query, options, buffers).unwrap();
    answer(&request)
        .unwrap()
        .merge(&request, buffers, &CancellationToken::new())
        .unwrap()
}

/// What a window lists of the search of its own computer's `root`.
fn here(root: &Path, query: &str, options: &Options, buffers: &Buffers) -> (Vec<Match>, Outcome) {
    let mut matches = Vec::new();
    let outcome = search(
        root,
        query,
        options,
        buffers,
        &CancellationToken::new(),
        |found| {
            matches.push(found);
            ControlFlow::Continue(())
        },
    )
    .unwrap();
    (matches, outcome)
}

fn paths(matches: &[Match]) -> Vec<&str> {
    matches
        .iter()
        .map(|found| found.path.to_str().unwrap())
        .collect()
}

#[test]
fn a_held_file_is_placed_and_not_read() {
    let folder = tempfile::tempdir().unwrap();
    write(
        folder.path(),
        &[
            ("a.txt", "tide\n"),
            ("b.txt", "tide on the disk\n"),
            ("c.txt", "tide\n"),
        ],
    );
    // One held file has gone from the disk, where a search finds no place
    // for it.
    let request = Request {
        root: folder.path().into(),
        query: "tide".into(),
        options: Options::default(),
        held: vec!["gone.txt".into(), "b.txt".into()],
    };
    let reply = answer(&request).unwrap();
    assert_eq!(paths(&reply.matches), ["a.txt", "c.txt"]);
    assert_eq!(reply.held, [Held { file: 1, before: 1 }]);
    assert_eq!(reply.summary, Summary::default());
}

#[test]
fn held_text_merges_to_what_a_local_search_finds() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let many = "tide\n".repeat(150);
    let names: Vec<_> = (0..20).map(|file| format!("d/{file:02}.txt")).collect();
    let mut files: Vec<_> = names.iter().map(|name| (&**name, &*many)).collect();
    files.extend([
        ("a.txt", "nothing\n"),
        ("b.txt", "tide\nebb\n"),
        ("c.txt", "ebb and tide\n"),
        ("z.txt", "ebb\n"),
    ]);
    write(root, &files);
    let too_many = "tide\n".repeat(300);
    for held in [
        buffers(&[]),
        // Before the first match, side by side, and after the last.
        buffers(&[
            ("a.txt", "one\r\ntide ebb\n"),
            ("b.txt", "saved over"),
            ("c.txt", "tide\rtide ebb"),
            ("z.txt", "tide, ebb"),
        ]),
        // More than a file may have, and more than a search may.
        buffers(&[("c.txt", &too_many), ("d/03.txt", &too_many)]),
    ] {
        for query in ["tide", "ebb"] {
            let options = Options::default();
            assert_eq!(
                there(root, query, &options, &held),
                here(root, query, &options, &held),
                "{query} with {:?}",
                held.keys()
            );
        }
    }
}

#[test]
fn a_held_file_that_is_ignored_or_filtered_out_is_not_searched() {
    let folder = tempfile::tempdir().unwrap();
    write(
        folder.path(),
        &[
            (".gitignore", "target/\n"),
            ("target/a.rs", ""),
            ("src/b.rs", ""),
            ("src/c.md", ""),
        ],
    );
    let held = buffers(&[
        ("target/a.rs", "tide"),
        ("src/b.rs", "tide"),
        ("src/c.md", "tide"),
    ]);
    let options = Options {
        only: "*.rs".into(),
        ..Options::default()
    };
    let (matches, _) = there(folder.path(), "tide", &options, &held);
    assert_eq!(paths(&matches), ["src/b.rs"]);
}

/// Control characters take six bytes each as JSON.
#[test]
fn the_largest_reply_fits_one_frame() {
    let folder = tempfile::tempdir().unwrap();
    let line = format!("{}\n", "\u{1}".repeat(SNIPPET_BYTES));
    let text = line.repeat(200);
    let deep = "\u{1}".repeat(165);
    let names: Vec<_> = (0..20).map(|file| format!("{deep}/{file:02}")).collect();
    let files: Vec<_> = names.iter().map(|name| (&**name, &*text)).collect();
    write(folder.path(), &files);
    let request = Request {
        root: folder.path().into(),
        query: "\u{1}".repeat(SNIPPET_BYTES),
        options: Options::default(),
        held: Vec::new(),
    };
    let reply = carry_out(&request, &CancellationToken::new()).unwrap();
    assert!(reply.summary.truncated);
    let bytes = reply.encode().unwrap().len();
    assert!(bytes > 4 * 1024 * 1024, "{bytes} bytes");
    // The most places a reply names, and the envelope around it.
    let room = MAX_HELD * 64 + 4 * 1024;
    assert!(bytes + room < MAX_FRAME_BYTES, "{bytes} bytes");
}

/// macOS refuses to make such a file.
#[cfg(target_os = "linux")]
#[test]
fn a_name_that_is_not_text_is_skipped() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let folder = tempfile::tempdir().unwrap();
    write(folder.path(), &[("a.txt", "tide")]);
    fs::write(folder.path().join(OsStr::from_bytes(b"b\xff")), "tide").unwrap();
    let (matches, outcome) = there(
        folder.path(),
        "tide",
        &Options::default(),
        &Buffers::default(),
    );
    assert_eq!(paths(&matches), ["a.txt"]);
    let skipped = Summary {
        skipped: 1,
        ..Summary::default()
    };
    assert_eq!(outcome, Outcome::Complete(skipped));
}

/// A window opens and draws what it lists, whatever the other computer says.
#[test]
fn what_no_search_finds_is_dropped() {
    let found = |path: &str| Match {
        path: path.into(),
        line: 0,
        range: 2..6,
        snippet: "é tide".into(),
        snippet_start: 0,
        to_line_end: true,
        neighbours: 0,
    };
    let sound = Match {
        range: 3..7,
        ..found("src/a.rs")
    };
    let reply = Reply {
        matches: vec![
            found("/etc/passwd"),
            found("../a.rs"),
            found(""),
            Match {
                line: usize::MAX,
                ..sound.clone()
            },
            // Within a character, before the snippet, and past its end.
            Match {
                range: 1..6,
                ..sound.clone()
            },
            Match {
                snippet_start: 4,
                ..sound.clone()
            },
            Match {
                range: 90..94,
                ..sound.clone()
            },
            Match {
                range: std::ops::Range { start: 3, end: 2 },
                ..sound.clone()
            },
            sound.clone(),
        ],
        held: vec![
            Held { file: 7, before: 0 },
            Held {
                file: 0,
                before: 90,
            },
            Held {
                file: 0,
                before: 90,
            },
        ],
        summary: Summary::default(),
    };
    let held = buffers(&[("z.txt", "tide")]);
    let request = Request::new(Path::new("/project"), "tide", &Options::default(), &held).unwrap();
    let (matches, _) = reply
        .merge(&request, &held, &CancellationToken::new())
        .unwrap();
    assert_eq!(matches[0], sound);
    assert_eq!(paths(&matches), ["src/a.rs", "z.txt"]);
}

#[test]
fn an_unknown_option_is_refused() {
    let request = Request::new(
        Path::new("/project"),
        "tide",
        &Options::default(),
        &Buffers::default(),
    )
    .unwrap();
    let sent = serde_json::to_value(&request).unwrap();
    assert_eq!(Request::decode(&sent.to_string()), Ok(request));
    for place in ["", "/options", "/options/find"] {
        let mut newer = sent.clone();
        newer.pointer_mut(place).unwrap()["sideways"] = true.into();
        let refused = Request::decode(&newer.to_string()).unwrap_err();
        assert!(refused.contains("sideways"), "{refused}");
    }
}

#[test]
fn what_cannot_be_searched_for_is_refused_before_it_is_sent() {
    let request = |root: &str, query: &str, options: &Options, held: &Buffers| {
        Request::new(Path::new(root), query, options, held).map(|_| ())
    };
    let options = Options::default();
    let none = Buffers::default();
    assert_eq!(request("/project", "tide", &options, &none), Ok(()));
    assert!(request("project", "tide", &options, &none).is_err());
    let long = "a".repeat(MAX_TERM_BYTES + 1);
    assert!(request("/project", &long, &options, &none).is_err());
    let filtered = Options {
        except: long,
        ..Options::default()
    };
    assert!(request("/project", "tide", &filtered, &none).is_err());
    let regex = Options {
        find: FindOptions {
            regex: true,
            ..FindOptions::default()
        },
        ..Options::default()
    };
    assert!(request("/project", "(", &regex, &none).is_err());
    let many = (0..=MAX_HELD)
        .map(|file| (PathBuf::from(file.to_string()), String::new()))
        .collect();
    assert!(request("/project", "tide", &options, &many).is_err());
}

#[test]
fn a_stopped_search_lists_nothing() {
    let folder = tempfile::tempdir().unwrap();
    write(folder.path(), &[("a.txt", "tide")]);
    let held = buffers(&[("a.txt", "tide")]);
    let request = Request::new(folder.path(), "tide", &Options::default(), &held).unwrap();
    let reply = answer(&request).unwrap();
    let stopped = CancellationToken::new();
    stopped.cancel();
    assert!(carry_out(&request, &stopped).is_err());
    assert_eq!(
        reply.merge(&request, &held, &stopped),
        Ok((Vec::new(), Outcome::Cancelled))
    );
}
