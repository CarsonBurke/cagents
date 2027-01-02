use super::*;
use std::{fs, sync::mpsc, thread, time::Duration};

fn write_fixture(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn run(root: &Path, query: &str, options: Options, limits: Limits) -> (Summary, Vec<Match>) {
    let mut matches = Vec::new();
    let result = search_with_limits(
        root,
        query,
        &options,
        &Buffers::new(),
        &CancellationToken::new(),
        |found| {
            matches.push(found);
            ControlFlow::Continue(())
        },
        limits,
    )
    .unwrap();
    let Outcome::Complete(summary) = result else {
        panic!("search cancelled");
    };
    (summary, matches)
}

#[test]
fn nested_ignore_rules_take_precedence_and_hidden_entries_can_be_enabled() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    write_fixture(
        root,
        &[
            (
                ".gitignore",
                "\u{feff}*.log\n/root-only.txt\nbuild/\n!.allowed\n",
            ),
            (".ignore", "!rescued.log\nignored.txt\n"),
            ("src/.gitignore", "*.bak\n!nested.log\n!ignored.txt\n"),
            ("src/.ignore", "!kept.bak\n"),
            ("root-only.txt", "needle"),
            ("rescued.log", "needle"),
            ("excluded.log", "needle"),
            ("build/output", "needle"),
            (".allowed", "needle"),
            (".hidden/entry", "needle"),
            (".Git/metadata", "needle"),
            ("src/root-only.txt", "needle"),
            ("src/nested.log", "needle"),
            ("src/ignored.txt", "needle"),
            ("src/kept.bak", "needle"),
            ("src/excluded.bak", "needle"),
            ("nested/.git", "gitdir: /unused"),
            ("nested/visible.log", "needle"),
        ],
    );
    let paths = |options| {
        let (summary, matches) = run(root, "needle", options, Limits::DEFAULT);
        assert_eq!(summary, Summary::default());
        let mut paths: Vec<_> = matches.into_iter().map(|found| found.path).collect();
        paths.sort();
        paths
    };
    let ordinary = paths(Options::default());
    assert_eq!(
        ordinary,
        [
            ".allowed",
            "nested/visible.log",
            "rescued.log",
            "src/kept.bak",
            "src/nested.log",
            "src/root-only.txt",
        ]
        .map(PathBuf::from)
    );
    let hidden = paths(Options {
        include_hidden: true,
        ..Options::default()
    });
    assert!(hidden.contains(&PathBuf::from(".hidden/entry")));
    assert!(!hidden.contains(&PathBuf::from("excluded.log")));
    let ignored = paths(Options {
        include_ignored: true,
        ..Options::default()
    });
    assert!(ignored.contains(&PathBuf::from("build/output")));
    assert!(!ignored.contains(&PathBuf::from(".hidden/entry")));
    let all = paths(Options {
        include_ignored: true,
        include_hidden: true,
        ..Options::default()
    });
    assert_eq!(all.len(), 12);
    assert!(
        all.iter()
            .all(|path| !path.ends_with(".git") && !path.starts_with(".Git"))
    );
}

#[test]
fn reports_exact_count_byte_and_per_file_limits() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    write_fixture(root, &[("a", "x x x"), ("b", "x")]);
    let options = Options::default();
    let (summary, full) = run(
        root,
        "x",
        options.clone(),
        Limits {
            matches: 4,
            ..Limits::DEFAULT
        },
    );
    assert_eq!(full.len(), 4);
    assert!(!summary.truncated);
    let total_bytes = full
        .iter()
        .map(|found| size_of::<Match>() + found.path.as_os_str().len() + found.snippet.len())
        .sum();
    for (limits, count, truncated) in [
        (
            Limits {
                matches: 2,
                ..Limits::DEFAULT
            },
            2,
            true,
        ),
        (
            Limits {
                result_bytes: total_bytes,
                ..Limits::DEFAULT
            },
            4,
            false,
        ),
        (
            Limits {
                result_bytes: total_bytes - 1,
                ..Limits::DEFAULT
            },
            3,
            true,
        ),
        (
            Limits {
                matches_per_file: 1,
                ..Limits::DEFAULT
            },
            2,
            true,
        ),
    ] {
        let (summary, matches) = run(root, "x", options.clone(), limits);
        assert_eq!(summary.truncated, truncated);
        assert_eq!(matches.len(), count);
        if limits.matches_per_file == 1 {
            assert_ne!(matches[0].path, matches[1].path);
        }
    }
}

#[test]
fn skips_entire_binary_and_oversize_files() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::write(root.join("nul.bin"), b"needle\n\0").unwrap();
    fs::write(root.join("bad-utf8"), b"needle\n\xff").unwrap();
    fs::write(root.join("large.txt"), b"needle......").unwrap();
    fs::write(root.join("exact.txt"), b"needle.....").unwrap();
    let (summary, matches) = run(
        root,
        "needle",
        Options::default(),
        Limits {
            file_bytes: 11,
            ..Limits::DEFAULT
        },
    );
    assert_eq!(
        summary,
        Summary {
            skipped: 3,
            truncated: false,
            too_large: 1,
        }
    );
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].path, Path::new("exact.txt"));
}

#[test]
fn reuses_find_options_and_native_line_coordinates() {
    let fixture = tempfile::tempdir().unwrap();
    write_fixture(fixture.path(), &[("example", "X+\ré x+\n\rx+word\r\nx+")]);
    let (summary, matches) = run(
        fixture.path(),
        "x+",
        Options {
            find: FindOptions {
                whole_word: true,
                ..FindOptions::default()
            },
            ..Options::default()
        },
        Limits::DEFAULT,
    );
    assert_eq!(summary, Summary::default());
    let coordinates: Vec<_> = matches
        .into_iter()
        .map(|found| (found.line, found.range))
        .collect();
    assert_eq!(coordinates, [(0, 0..2), (1, 3..5), (3, 0..2)]);
    assert!(
        search(
            fixture.path(),
            "(",
            &Options {
                find: FindOptions {
                    regex: true,
                    ..FindOptions::default()
                },
                ..Options::default()
            },
            &Buffers::new(),
            &CancellationToken::new(),
            |_| panic!("invalid query published a match")
        )
        .is_err()
    );
}

#[test]
fn cancelled_worker_releases_the_walk_between_matches() {
    let fixture = tempfile::tempdir().unwrap();
    write_fixture(fixture.path(), &[("one/a", "needle"), ("two/b", "needle")]);
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let (first, first_result) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    let (done, outcome) = mpsc::channel();
    let worker = thread::spawn(move || {
        let mut delivered = 0;
        let result = search(
            fixture.path(),
            "needle",
            &Options::default(),
            &Buffers::new(),
            &worker_token,
            |_| {
                delivered += 1;
                if delivered == 1 {
                    first.send(()).unwrap();
                    resumed.recv().unwrap();
                }
                ControlFlow::Continue(())
            },
        );
        done.send((result, delivered)).unwrap();
    });
    let timeout = Duration::from_secs(30);
    first_result.recv_timeout(timeout).unwrap();
    token.cancel();
    resume.send(()).unwrap();
    assert_eq!(
        outcome.recv_timeout(timeout).unwrap(),
        (Ok(Outcome::Cancelled), 1)
    );
    worker.join().unwrap();
}

#[test]
fn ignores_symlinks_and_does_not_wait_on_an_ignore_fifo() {
    use std::{ffi::CString, os::unix::fs::symlink};

    let fixture = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write_fixture(fixture.path(), &[("inside", "needle")]);
    write_fixture(outside.path(), &[("outside", "needle")]);
    symlink(outside.path(), fixture.path().join("link")).unwrap();
    symlink(
        outside.path().join("outside"),
        fixture.path().join("linked-file"),
    )
    .unwrap();
    let fifo = CString::new(
        fixture
            .path()
            .join(".ignore")
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    // SAFETY: fifo holds a NUL-terminated path inside the private fixture.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let (done, outcome) = mpsc::channel();
    let worker = thread::spawn(move || {
        done.send(run(
            fixture.path(),
            "needle",
            Options::default(),
            Limits::DEFAULT,
        ))
        .unwrap();
    });
    let (summary, matches) = outcome.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(summary, Summary::default());
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].path, Path::new("inside"));
    worker.join().unwrap();
}

#[test]
fn does_not_publish_from_a_subtree_moved_out_of_the_root() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("checkout");
    let moved = fixture.path().join("moved");
    // More than are read ahead of the match being published.
    let names: Vec<_> = (0..1000).map(|file| format!("subtree/{file:04}")).collect();
    let files: Vec<_> = names.iter().map(|name| (&**name, "needle")).collect();
    write_fixture(&root, &files);

    let mut matches = Vec::new();
    let result = search(
        &root,
        "needle",
        &Options::default(),
        &Buffers::new(),
        &CancellationToken::new(),
        |found| {
            matches.push(found);
            if matches.len() == 1 {
                fs::rename(root.join("subtree"), &moved).unwrap();
            }
            ControlFlow::Continue(())
        },
    )
    .unwrap();

    let Outcome::Complete(summary) = result else {
        panic!("search cancelled");
    };
    assert!(summary.skipped > 0 && matches.len() < files.len());
    assert_eq!(summary.skipped + matches.len(), files.len());
    // In the order they are listed, whichever thread read them first.
    assert!(matches.is_sorted_by(|one, next| one.path < next.path));
}

#[test]
fn path_patterns_choose_the_files_and_unsaved_text_is_what_is_searched() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    write_fixture(
        root,
        &[
            ("README.md", "needle"),
            ("src/app.rs", "needle"),
            ("src/tests/app.rs", "needle"),
            ("lib/deep/mod.rs", "needle"),
            ("lib/deep/notes.txt", "needle"),
        ],
    );
    let paths = |only: &str, except: &str| {
        let options = Options {
            only: only.into(),
            except: except.into(),
            ..Options::default()
        };
        let (_, matches) = run(root, "needle", options, Limits::DEFAULT);
        matches
            .into_iter()
            .map(|found| found.path.display().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(paths("*.md", ""), ["README.md"]);
    assert_eq!(
        paths("src/**, *.md", ""),
        ["README.md", "src/app.rs", "src/tests/app.rs"]
    );
    assert_eq!(paths("src", "tests"), ["src/app.rs"]);
    assert_eq!(
        paths("./lib/**/*.{rs,txt}", ""),
        ["lib/deep/mod.rs", "lib/deep/notes.txt"]
    );
    assert_eq!(paths("", "*.rs, lib"), ["README.md"]);

    let search_buffers = |query: &str| {
        let buffers = Buffers::from([(PathBuf::from("src/app.rs"), "one\nedited\n".into())]);
        let options = Options {
            only: "src/app.rs".into(),
            ..Options::default()
        };
        let mut lines = Vec::new();
        search(
            root,
            query,
            &options,
            &buffers,
            &CancellationToken::new(),
            |found| {
                lines.push(found.line);
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        lines
    };
    assert_eq!(search_buffers("edited"), [1]);
    assert!(
        search_buffers("needle").is_empty(),
        "the reader has replaced it"
    );
    let broken = search(
        root,
        "needle",
        &Options {
            only: "src/{a".into(),
            ..Options::default()
        },
        &Buffers::new(),
        &CancellationToken::new(),
        |_| panic!("a broken pattern published a match"),
    );
    assert!(broken.unwrap_err().contains("src/{a"));
}

/// Files are first asked whether they hold a match at all, which must not
/// lose one that only a line on its own has.
#[test]
fn matches_at_the_edges_of_lines_are_found_among_other_lines() {
    let fixture = tempfile::tempdir().unwrap();
    write_fixture(
        fixture.path(),
        &[("a.txt", "first\r\n needle, x\nneedle\n\nlast")],
    );
    for (query, whole_word, expected) in [
        ("^needle", false, 1),
        ("needle$", false, 1),
        (r"\Aneedle\z", false, 1),
        ("[^n]needle[^e]", false, 1),
        ("[^,]$", false, 4),
        (r"\bneedle\b", false, 2),
        ("needle", true, 2),
        (r"\Bx|st\b", false, 2),
    ] {
        let options = Options {
            find: FindOptions {
                regex: true,
                whole_word,
                ..FindOptions::default()
            },
            ..Options::default()
        };
        let (_, matches) = run(fixture.path(), query, options, Limits::DEFAULT);
        assert_eq!(matches.len(), expected, "{query}");
    }
}

#[test]
fn literal_case_sensitive_fast_path_matches_regex_output_exactly() {
    let fixture = tempfile::tempdir().unwrap();
    write_fixture(
        fixture.path(),
        &[
            (
                "nested/plain/file.txt",
                "alpha\r\nbeta Needle beta Needle\r\nNeedle\nNEEDLE\ncafé Needle end\ntail",
            ),
            ("nested/plain/empty_hits.txt", "nothing here\njust text\n"),
            ("nested/plain/sub/deep.txt", "before\nNeedle\nafter"),
        ],
    );
    let literal_options = Options {
        find: FindOptions {
            case_sensitive: true,
            regex: false,
            whole_word: false,
        },
        ..Options::default()
    };
    let regex_options = Options {
        find: FindOptions {
            case_sensitive: true,
            regex: true,
            whole_word: false,
        },
        ..Options::default()
    };
    let (lit_outcome, lit_matches) =
        run(fixture.path(), "Needle", literal_options, Limits::DEFAULT);
    let (re_outcome, re_matches) = run(fixture.path(), "Needle", regex_options, Limits::DEFAULT);
    assert_eq!(lit_outcome, re_outcome);
    assert_eq!(lit_matches, re_matches);
    assert_eq!(lit_matches.len(), 5);

    // Multi-line literal query produces zero matches (lines never contain newlines).
    let (_, newline_matches) = run(
        fixture.path(),
        "Needle\nNEEDLE",
        Options {
            find: FindOptions {
                case_sensitive: true,
                regex: false,
                whole_word: false,
            },
            ..Options::default()
        },
        Limits::DEFAULT,
    );
    assert!(newline_matches.is_empty());

    // Per-file truncation matches regex mode.
    let tight = Limits {
        matches_per_file: 2,
        ..Limits::DEFAULT
    };
    let (lit_tight, lit_tight_matches) = run(
        fixture.path(),
        "Needle",
        Options {
            find: FindOptions {
                case_sensitive: true,
                regex: false,
                whole_word: false,
            },
            ..Options::default()
        },
        tight,
    );
    let (re_tight, re_tight_matches) = run(
        fixture.path(),
        "Needle",
        Options {
            find: FindOptions {
                case_sensitive: true,
                regex: true,
                whole_word: false,
            },
            ..Options::default()
        },
        tight,
    );
    assert_eq!(lit_tight, re_tight);
    assert_eq!(lit_tight_matches, re_tight_matches);
}
