use std::{fs, path::PathBuf, process::Command};

use tempfile::tempdir;

use super::*;
use crate::repository::{DiffSide, Oid, ValidatedRefName};

/// Comparisons whose hunks a patch has to carry exactly: several far
/// apart, two within each other's context, CRLF, a final line gaining
/// or losing its newline, a line ending changing alone, and an empty
/// file that exists.
const HUNK_CASES: &[(&str, &str, &str)] = &[
    (
        "separate",
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n",
        "1\ntwo\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\neighteen and on\n",
    ),
    (
        "adjacent",
        "a\nb\nc\nd\ne\nf\ng\nh\n",
        "a\nb\nC\nd\nE\nf\ng\nh\n",
    ),
    (
        "crlf",
        "one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\neight\r\n",
        "one\r\n2\r\nthree\r\nfour\r\nfive\r\nsix\r\n7\r\neight\r\n",
    ),
    ("loses newline", "a\nb\nc\n", "a\nb\nc"),
    ("gains newline", "a\nb\nc", "a\nb\nc\nd\n"),
    ("neither newline", "a\nb\nc", "a\nB\nc"),
    ("ending only", "a\r\nb\nc\n", "a\nb\nc\n"),
    ("filled", "", "x\ny\n"),
    ("emptied", "x\ny\n", ""),
];

fn git_output(root: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "core.autocrlf=false", "-c", "core.fsmonitor=false"])
        .args(arguments)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// A repository whose index holds `staged` as `f.txt`.
fn indexed(staged: &str) -> tempfile::TempDir {
    let directory = tempdir().unwrap();
    git_output(directory.path(), &["init", "-q"]);
    fs::write(directory.path().join("f.txt"), staged).unwrap();
    git_output(directory.path(), &["add", "f.txt"]);
    directory
}

fn index_text(root: &Path) -> String {
    String::from_utf8(git_output(root, &["show", ":f.txt"])).unwrap()
}

/// Applies hunk `index` of `model` to the index through the service,
/// as staging (`target` Before, the index) or unstaging (After) does.
fn apply_hunk(root: &Path, model: &DiffModel, index: usize, target: PatchTarget) {
    let staging = target == PatchTarget::Before;
    let request = crate::repository::IndexPatchRequest {
        worktree: root.to_path_buf(),
        path: RepoPath::parse("f.txt").unwrap(),
        index: if staging { &model.before } else { &model.after }.to_string(),
        hunks: model.hunk_patch(index, target).unwrap(),
        worktree_text: staging.then(|| model.after.to_string()),
    };
    let outcome = cagents_source_control::Index::new(&RepositoryService::system("git"))
        .apply_index_patch(&request, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(outcome, crate::repository::MutationOutcome::Applied { .. }),
        "{outcome:?} for\n{}",
        request.hunks
    );
}

/// `text` with the lines `own` replaced by `other`'s lines `theirs`.
fn spliced(text: &str, own: &Range<u32>, other: &str, theirs: &Range<u32>) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let replacement = other
        .split_inclusive('\n')
        .skip(theirs.start as usize)
        .take(theirs.len());
    lines[..own.start as usize]
        .iter()
        .copied()
        .chain(replacement)
        .chain(lines[own.end as usize..].iter().copied())
        .collect()
}

/// Staging one hunk moves exactly that hunk into the index, whichever
/// it is, and staging them one at a time arrives at the working text.
#[test]
fn staging_one_hunk_moves_only_that_hunk_into_the_index() {
    for (name, before, after) in HUNK_CASES {
        let model = build_diff(before, after);
        assert!(!model.hunks.is_empty(), "{name}");
        for (index, hunk) in model.hunks.iter().enumerate() {
            let repository = indexed(before);
            apply_hunk(repository.path(), &model, index, PatchTarget::Before);
            assert_eq!(
                index_text(repository.path()),
                spliced(before, &hunk.before, after, &hunk.after),
                "{name} hunk {index}"
            );
        }
        let repository = indexed(before);
        loop {
            let staged = index_text(repository.path());
            let remaining = build_diff(&staged, after);
            if remaining.hunks.is_empty() {
                break;
            }
            apply_hunk(repository.path(), &remaining, 0, PatchTarget::Before);
        }
        assert_eq!(index_text(repository.path()), *after, "{name}");
    }
}

/// Unstaging checks the patch against the index, the new side, so a
/// staged hunk next to another comes out alone.
#[test]
fn unstaging_one_hunk_gives_the_index_back_only_that_hunk() {
    for (name, before, after) in HUNK_CASES {
        let model = build_diff(before, after);
        for (index, hunk) in model.hunks.iter().enumerate() {
            let repository = indexed(after);
            apply_hunk(repository.path(), &model, index, PatchTarget::After);
            assert_eq!(
                index_text(repository.path()),
                spliced(after, &hunk.after, before, &hunk.before),
                "{name} hunk {index}"
            );
        }
    }
}

#[test]
fn a_reversal_gives_one_hunk_back_its_old_lines() {
    for (name, before, after) in HUNK_CASES {
        let model = build_diff(before, after);
        for (index, hunk) in model.hunks.iter().enumerate() {
            let (span, restored) = model.hunk_reversal(index).unwrap();
            let mut reverted = after.to_string();
            reverted.replace_range(span, restored);
            assert_eq!(
                reverted,
                spliced(after, &hunk.after, before, &hunk.before),
                "{name} hunk {index}"
            );
        }
    }
    assert!(build_diff("a\n", "b\n").hunk_reversal(1).is_none());
}

#[test]
fn a_patch_marks_the_final_line_without_a_newline() {
    let model = build_diff("a\nb\nc\n", "a\nb\nc");
    assert_eq!(
        model.hunk_patch(0, PatchTarget::Before).unwrap(),
        "@@ -1,3 +1,3 @@\n a\n b\n-c\n+c\n\\ No newline at end of file\n"
    );
    assert_eq!(
        build_diff("", "x\n")
            .hunk_patch(0, PatchTarget::Before)
            .unwrap(),
        "@@ -0,0 +1,1 @@\n+x\n"
    );
}

/// [`build_diff`] for a reader who has asked to ignore whitespace.
fn build_unspaced(before: &str, after: &str) -> DiffModel {
    build_plain_diff(
        before.into(),
        after.into(),
        AUTO,
        MONO,
        true,
        &CancellationToken::new(),
    )
    .unwrap()
}

/// The new-side lines `model` shows as added.
fn added_lines(model: &DiffModel) -> Vec<&str> {
    model
        .inline_rows
        .iter()
        .filter(|row| row.kind == DiffRowKind::Addition)
        .map(|row| model.inline_text(row))
        .collect()
}

#[test]
fn ignoring_whitespace_hides_a_reindent_and_counts_its_lines() {
    let before = "fn f() {\nlet a = 1;\nlet b = 2;\n}\n";
    let after = "fn f() {\n    let a = 1;\n\tlet  b = 2;  \r\n}\n";
    let exact = build_diff(before, after);
    assert_eq!((exact.additions, exact.deletions), (2, 2));
    assert_eq!(exact.hidden_whitespace(), 0);

    let model = build_unspaced(before, after);
    assert!(model.is_empty() && model.hunks.is_empty());
    assert_eq!(model.hidden_whitespace(), 2);
    assert_eq!(model.line_counts, [4, 4]);
    assert_eq!(model.unchanged_runs(DiffMode::Inline).len(), 1);
    // Each side keeps its own text, and one row for both shows the new one.
    let row = &model.split_rows[1];
    assert_eq!(model.split_old_text(row), Some("let a = 1;"));
    assert_eq!(model.split_new_text(row), Some("    let a = 1;"));
    assert!(model.hides_whitespace_in(row));
    assert!(!model.hides_whitespace_in(&model.split_rows[0]));
    assert_eq!(model.inline_text(&model.inline_rows[1]), "    let a = 1;");
    assert_eq!(model.inline_text(&model.inline_rows[2]), "\tlet  b = 2;  ");
}

/// The layouts number their rows differently after a changed line, and count
/// the same hidden changes in the same lines.
#[test]
fn hidden_whitespace_is_counted_within_a_run_in_both_layouts() {
    let model = build_unspaced("a\nb\nold\nc\nd\ne\n", "  a\nb\nnew\nc\n  d\n  e\n");
    assert_eq!(model.hidden_whitespace(), 3);
    for mode in [DiffMode::Inline, DiffMode::Split] {
        let [first, last] = model.unchanged_runs(mode) else {
            panic!("one changed line lies between two runs");
        };
        let hidden = |run, rows| model.hidden_whitespace_in(mode, run, &rows);
        assert_eq!(hidden(0, first.clone()), 1, "{mode:?}");
        assert_eq!(hidden(0, first.start + 1..first.end), 0, "{mode:?}");
        assert_eq!(hidden(1, last.clone()), 2, "{mode:?}");
        assert_eq!(hidden(1, last.start..last.end - 1), 1, "{mode:?}");
    }
    let exact = build_diff("a\n", "a\n");
    assert_eq!(exact.hidden_whitespace_in(DiffMode::Inline, 0, &(0..1)), 0);
}

#[test]
fn ignoring_whitespace_keeps_joined_words_blank_lines_and_other_spaces() {
    for (before, after, added) in [
        ("foo bar\n", "foobar\n", vec!["foobar"]),
        ("a\nb\n", "a\n\nb\n", vec![""]),
        ("a\nb\n", "a\n   \nb\n", vec!["   "]),
        ("a b\n", "a\u{a0}b\n", vec!["a\u{a0}b"]),
        ("a\n", "\u{2003}a\n", vec!["\u{2003}a"]),
        ("a\nb\n", "a\nb", vec!["b [no newline]"]),
        ("", "  ", vec!["  "]),
    ] {
        let model = build_unspaced(before, after);
        assert_eq!(added_lines(&model), added, "{before:?} -> {after:?}");
        assert_eq!(model.hidden_whitespace(), 0, "{before:?} -> {after:?}");
    }
    let removed = build_unspaced("a\n\nb\n", "a\nb\n");
    assert_eq!((removed.additions, removed.deletions), (0, 1));
}

#[test]
fn lines_equal_but_for_whitespace_hash_equally() {
    use std::hash::{BuildHasher as _, RandomState};
    let state = RandomState::new();
    let same = ["a b\n", "  a\tb\r\n", "a  b \n", "\ta \t b\n"];
    for line in same {
        assert_eq!(Unspaced(line), Unspaced(same[0]));
        assert_eq!(
            state.hash_one(Unspaced(line)),
            state.hash_one(Unspaced(same[0])),
            "{line:?}"
        );
    }
    for other in ["ab\n", "a b", "a\u{a0}b\n", "\n", "b a\n", ""] {
        assert_ne!(Unspaced(other), Unspaced(same[0]), "{other:?}");
    }
}

/// A hunk's patch carries the lines as they are, so it still applies, even
/// where the hunk is only there for a final newline.
#[test]
fn hunks_found_without_whitespace_still_patch_exactly() {
    let (before, after) = ("a\nb", "a\n  b\nc\n");
    let model = build_unspaced(before, after);
    assert_eq!(model.hidden_whitespace(), 0);
    assert_eq!(model.hunks.len(), 1);
    let repository = indexed(before);
    apply_hunk(repository.path(), &model, 0, PatchTarget::Before);
    assert_eq!(index_text(repository.path()), after);

    for (name, before, after) in HUNK_CASES {
        let model = build_unspaced(before, after);
        for (index, hunk) in model.hunks.iter().enumerate() {
            let repository = indexed(before);
            apply_hunk(repository.path(), &model, index, PatchTarget::Before);
            assert_eq!(
                index_text(repository.path()),
                spliced(before, &hunk.before, after, &hunk.after),
                "{name} hunk {index}"
            );
        }
    }
}

#[test]
fn a_changed_line_marks_no_whitespace_while_it_is_ignored() {
    let (before, after) = ("let value = one;\n", "    let value = two;\n");
    let marks = |model: &DiffModel| -> Vec<String> {
        let row = &model.split_rows[0];
        let text = model.split_new_text(row).unwrap();
        row.new_changed
            .iter()
            .map(|range| text[range.clone()].to_owned())
            .collect()
    };
    assert_eq!(marks(&build_diff(before, after)), ["    ", "two"]);
    let model = build_unspaced(before, after);
    assert_eq!(marks(&model), ["two"]);
    assert_eq!(
        model.inline_rows[1].changed,
        model.split_rows[0].new_changed
    );
    // Where a space is all that changed, it is what the line has to show.
    assert_eq!(marks(&build_unspaced("if(x) {\n", "if (x) {\n")), [" "]);
}

/// Ignoring whitespace can take another line for the one that moved, without
/// hiding any change, and then its hunks are not the file's.
#[test]
fn hunks_say_whether_an_exact_comparison_has_them_too() {
    let (before, after) = ("y\nx\n  x\n", "x\ny\n");
    let model = build_unspaced(before, after);
    assert_eq!(model.hidden_whitespace(), 0);
    assert_ne!(model.hunks, build_diff(before, after).hunks);
    assert!(!model.has_exact_hunks());

    assert!(build_diff(before, after).has_exact_hunks());
    assert!(build_unspaced("a\nb\n", "a\nc\n").has_exact_hunks());
    assert!(build_unspaced("a\n", "a\n").has_exact_hunks());
    assert!(!build_unspaced("a\nb\n", " a\nc\n").has_exact_hunks());
}

/// The plain rows are measured before any colours tell the sides apart.
#[test]
fn a_plain_width_covers_a_new_side_wider_only_in_whitespace() {
    let wide = format!("{}value\n", " ".repeat(60));
    assert_eq!(
        build_unspaced("value\n", &wide).max_line_width,
        build_diff(&wide, &wide).max_line_width
    );
}

/// The editor marks lines from this whichever way its diff is shown.
#[test]
fn ignoring_whitespace_still_knows_every_line_that_was_added() {
    let (before, after) = ("a\nb\nc\nd\n", "a\n  b\nc\nD\ne\n");
    let model = build_unspaced(before, after);
    assert_eq!(added_lines(&model), ["D", "e"]);
    assert_eq!(
        model.ignored_whitespace.as_ref().unwrap().added,
        diff_added_source_lines(before, after, &CancellationToken::new()).unwrap()
    );
}

/// The default syntax theme, spelled once for the call sites that only
/// need *a* theme rather than a particular one.
const AUTO: crate::settings::SyntaxTheme = crate::settings::SyntaxTheme::Auto;
const MONO: cosmic::iced::Font = cosmic::iced::Font::MONOSPACE;

#[test]
fn syntax_job_shares_892_real_parsers_and_releases_grammar_after_last_owner() {
    let cache = Arc::new(SyntaxCache::new(std::time::Duration::ZERO));
    let job = cache.acquire();
    let grammar = Arc::downgrade(&job.0);
    let source = "let answer = values.iter().map(|value| value + 1);\n";
    let mut expected = None;
    for _ in 0..892 {
        let lease = cache.acquire();
        assert!(Arc::ptr_eq(&job.0, &lease.0));
        let mut parser = HighlightParser::with_syntaxes("rust", AUTO, lease);
        let spans = parser.line(source, &CancellationToken::new()).unwrap();
        assert!(!spans[0].is_empty());
        if let Some(expected) = &expected {
            assert_eq!(&spans, expected);
        } else {
            expected = Some(spans);
        }
    }
    assert_eq!(cache.loads.load(std::sync::atomic::Ordering::Relaxed), 1);
    let mut streaming = HighlightParser::with_syntaxes("rust", AUTO, cache.acquire());
    streaming
        .line("/* open\n", &CancellationToken::new())
        .unwrap();
    drop(job);
    assert!(
        grammar.upgrade().is_some(),
        "live streaming parser owns its grammar"
    );
    streaming
        .line("still comment */ let x = 1;\n", &CancellationToken::new())
        .unwrap();
    drop(streaming);
    assert!(
        grammar.upgrade().is_none(),
        "no process strong owner remains"
    );
    let next_job = cache.acquire();
    assert_eq!(cache.loads.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert!(next_job.syntaxes().find_syntax_by_token("rust").is_some());
}

#[test]
fn concurrent_syntax_leases_share_one_actual_grammar_until_all_parsers_finish() {
    let cache = Arc::new(SyntaxCache::new(std::time::Duration::ZERO));
    let (sender, receiver) = std::sync::mpsc::channel();
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let cache = cache.clone();
            let sender = sender.clone();
            std::thread::spawn(move || {
                let mut parser = HighlightParser::with_syntaxes("rust", AUTO, cache.acquire());
                let spans = parser
                    .line("fn main() {}\n", &CancellationToken::new())
                    .unwrap();
                assert!(!spans[0].is_empty());
                sender.send(parser).unwrap();
            })
        })
        .collect();
    drop(sender);
    let mut parsers = Vec::new();
    for _ in 0..4 {
        parsers.push(
            receiver
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap(),
        );
    }
    for thread in threads {
        thread.join().unwrap();
    }
    let grammar = Arc::downgrade(&parsers[0].syntaxes.0);
    assert!(
        parsers
            .iter()
            .all(|parser| Arc::ptr_eq(&parsers[0].syntaxes.0, &parser.syntaxes.0))
    );
    assert_eq!(cache.loads.load(std::sync::atomic::Ordering::Relaxed), 1);
    while parsers.len() > 1 {
        parsers.pop();
    }
    assert!(grammar.upgrade().is_some());
    parsers.clear();
    assert!(grammar.upgrade().is_none());
}

#[test]
fn messages_prepared_one_after_another_share_one_grammar_until_it_idles() {
    let linger = std::time::Duration::from_millis(500);
    let cache = Arc::new(SyntaxCache::new(linger));
    let loads = || cache.loads.load(std::sync::atomic::Ordering::Relaxed);
    let parse = |line: &str| {
        let mut parser = HighlightParser::with_syntaxes("rust", AUTO, cache.acquire());
        parser.line(line, &CancellationToken::new()).unwrap();
        parser
    };
    let first = parse("fn first() {}\n");
    let grammar = Arc::downgrade(&first.syntaxes.0);
    let palettes = Arc::downgrade(&first.palettes);
    drop(first);
    // The first message's parser has finished; the next one, moments
    // later, finds the same compiled grammar and the styles met so far.
    let parser = parse("fn second() {}\n");
    assert!(Arc::ptr_eq(&parser.syntaxes.0, &grammar.upgrade().unwrap()));
    assert!(Arc::ptr_eq(&parser.palettes, &palettes.upgrade().unwrap()));
    // A parser that runs longer than the linger keeps it lingering from
    // when it finishes, not from when it started.
    std::thread::sleep(linger * 2);
    drop(parser);
    let parser = parse("fn third() {}\n");
    assert!(Arc::ptr_eq(&parser.syntaxes.0, &grammar.upgrade().unwrap()));
    drop(parser);
    assert_eq!(loads(), 1);
    // Unused for longer than it lingers, it goes, and the styles with it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while grammar.upgrade().is_some() || palettes.upgrade().is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "an idle grammar is released"
        );
        std::thread::sleep(linger / 4);
    }
    assert!(!cache.retained().releasing);
    let _next = cache.acquire();
    assert_eq!(loads(), 2);
}

/// Code nested ever deeper makes new stacks of scopes without end.
#[test]
fn the_styles_parsers_share_are_bounded_and_stay_right() {
    let scopes: Vec<_> = (0..70)
        .map(|n| {
            let kind = ["keyword", "string", "comment", "constant", "meta"][n % 5];
            parsing::Scope::new(&format!("{kind}.shared-styles-{n}")).unwrap()
        })
        .collect();
    assert!(scopes.len().pow(2) > Palettes::MOST_STYLES);
    let palettes = Palettes::new(AUTO);
    for outer in &scopes {
        for inner in &scopes {
            palettes.style(&[*outer, *inner]);
        }
    }
    assert!(palettes.styles.read().unwrap().len() <= Palettes::MOST_STYLES);
    let [light, dark] = [false, true]
        .map(|dark| highlighting::Highlighter::new(crate::syntax_theme::syntect_theme(AUTO, dark)));
    for inner in &scopes {
        // Of the first of these nothing is kept any more, and of the last all.
        for outer in [scopes[0], scopes[69]] {
            let stack = [outer, *inner];
            assert_eq!(
                palettes.style(&stack),
                [&light, &dark].map(|palette| palette.style_mod_for_stack(&stack)),
            );
        }
    }
}

/// What keeping the grammar costs the process, and whether letting it go
/// gives that back: resident memory before a load, while kept after
/// highlighting a few languages, and once the linger has passed.
// Reads glibc's resident set from `/proc` and trims glibc's heap.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "measurement; run with --ignored --nocapture"]
fn what_a_kept_grammar_costs_the_process() {
    fn resident_mib() -> f64 {
        let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
        let pages: f64 = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
        pages * 4096.0 / (1024.0 * 1024.0)
    }
    let linger = std::time::Duration::from_millis(300);
    let cache = Arc::new(SyntaxCache::new(linger));
    let before = resident_mib();
    let grammar = {
        let lease = cache.acquire();
        let grammar = Arc::downgrade(&lease.0);
        drop(lease);
        for (language, line) in [
            ("rust", "fn main() { let x = vec![1, 2, 3]; }\n"),
            ("python", "def main():\n"),
            ("ts", "const x: number = 1;\n"),
            ("sh", "for f in *; do echo \"$f\"; done\n"),
        ] {
            let mut parser = HighlightParser::with_syntaxes(language, AUTO, cache.acquire());
            parser.line(line, &CancellationToken::new()).unwrap();
        }
        grammar
    };
    let kept = resident_mib();
    while grammar.upgrade().is_some() || cache.retained().releasing {
        std::thread::sleep(linger / 4);
    }
    let released = resident_mib();
    let clock = std::time::Instant::now();
    // SAFETY: malloc_trim only returns free heap pages to the system.
    unsafe { libc::malloc_trim(0) };
    let trim = clock.elapsed();
    let trimmed = resident_mib();
    println!(
        "resident {before:.1} MiB before, {kept:.1} MiB kept, {released:.1} MiB released, \
             {trimmed:.1} MiB after a {:.1} ms malloc_trim",
        trim.as_secs_f64() * 1e3
    );
}

#[test]
fn only_a_grammar_a_lease_can_join_at_once_counts_as_loaded() {
    let cache = Arc::new(SyntaxCache::new(std::time::Duration::ZERO));
    assert!(!cache.is_loaded());
    let lease = cache.acquire();
    assert!(cache.is_loaded());
    let loading = cache.retained();
    assert!(
        !cache.is_loaded(),
        "a load in progress is not waited for on the caller's thread"
    );
    drop(loading);
    drop(lease);
    assert!(!cache.is_loaded());
    assert_eq!(cache.loads.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[test]
fn cancelled_and_unwound_syntax_jobs_release_their_actual_grammar() {
    let cache = Arc::new(SyntaxCache::new(std::time::Duration::ZERO));
    let job = cache.acquire();
    let grammar = Arc::downgrade(&job.0);
    let mut parser = HighlightParser::with_syntaxes("rust", AUTO, cache.acquire());
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    assert!(parser.line("fn cancelled() {}\n", &cancellation).is_err());
    drop(parser);
    drop(job);
    assert!(grammar.upgrade().is_none());

    let job = cache.acquire();
    let grammar = Arc::downgrade(&job.0);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut parser = HighlightParser::with_syntaxes("rust", AUTO, job);
        parser
            .line("fn actual() {}\n", &CancellationToken::new())
            .unwrap();
        panic!("fixture job unwind after actual grammar work");
    }));
    assert!(result.is_err());
    assert!(grammar.upgrade().is_none());
}

/// The diff surface and the editable buffer must agree for *every*
/// palette, not only the default: they are two highlighters over the same
/// grammar, so the same file would otherwise show different colours
/// depending on which tab it is open in.
#[test]
fn shared_parser_matches_editor_highlighting_across_multiline_and_unicode() {
    for (path, source) in [
        (
            "sample.rs",
            "/* outer\n/* nested */ still comment\n*/\nlet café = \"a\\\"b\";\r\n/// docs\nfn office() {}\n",
        ),
        (
            "sample.py",
            "value = '''multiline\n雪 e\u{301}\n'''\ndef office():\n\treturn \"ffi\"\n",
        ),
        (
            "sample.js",
            "const template = `a\n${value + \"雪\"}\nz`;\n/* comment\n*/ let b = /x+/g;\nif (typeof b in c) {}",
        ),
        ("unknown.unsupported", "plain\t雪\r\n\nlast"),
    ] {
        use crate::settings::{AppTheme, SyntaxTheme};
        use cosmic::iced::advanced::text::Highlighter as _;
        for theme in [
            SyntaxTheme::Auto,
            SyntaxTheme::SolarizedDark,
            SyntaxTheme::Mocha,
            SyntaxTheme::Ocean,
            SyntaxTheme::Eighties,
            SyntaxTheme::InspiredGitHub,
            SyntaxTheme::App(AppTheme::Dracula),
            SyntaxTheme::App(AppTheme::CatppuccinLatte),
        ] {
            let actual =
                highlight_side(source, Path::new(path), theme, &CancellationToken::new()).unwrap();
            for (palette, dark) in [false, true].into_iter().enumerate() {
                let mut editor =
                    crate::editor_highlight::Highlighter::new(&crate::editor_highlight::Settings {
                        code: highlighter_settings(Path::new(path), theme, dark),
                        markdown: false,
                        font: cosmic::iced::Font::MONOSPACE,
                    });
                let ink = cosmic::Theme::dark();
                let expected = source
                    .split_inclusive('\n')
                    .map(|line| {
                        let line = line
                            .strip_suffix("\r\n")
                            .or_else(|| line.strip_suffix('\n'))
                            .unwrap_or(line);
                        editor
                            .highlight_line(line)
                            .map(|(range, highlight)| {
                                let format = crate::editor_highlight::format(&highlight, &ink);
                                SyntaxSpan::from_parts(range, format.color, format.font)
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>();
                assert_eq!(actual[palette], expected, "{path}, {theme:?}, dark={dark}");
            }
        }
    }
}

#[test]
fn source_lines_map_to_rows_across_deleted_rows_in_both_layouts() {
    let model = build_diff("one\ndeleted\ntwo\n", "one\ntwo\n");
    for mode in [DiffMode::Inline, DiffMode::Split] {
        let second = model.row_at_new_line(mode, 2).unwrap();
        assert_eq!(model.new_line_at_row(mode, second), Some(2));
        // The deleted row directly above line 2 stays in view.
        assert_eq!(second, 1, "{mode:?}");
        // The exact lookup lands on line 2's own row without walking back.
        assert_eq!(model.exact_row_at_new_line(mode, 2), Some(2), "{mode:?}");
        assert_eq!(model.row_at_new_line(mode, 1), Some(0));
        assert_eq!(model.exact_row_at_new_line(mode, 1), Some(0));
        assert_eq!(model.new_line_at_row(mode, 1), Some(2), "{mode:?}");
        assert_eq!(model.new_line_at_row(mode, usize::MAX), Some(2));
        assert_eq!(
            model.row_at_new_line(mode, 99),
            Some(model.row_count(mode) - 1)
        );
        assert_eq!(
            model.exact_row_at_new_line(mode, 99),
            Some(model.row_count(mode) - 1)
        );
    }
    assert_eq!(
        build_diff("", "").row_at_new_line(DiffMode::Inline, 1),
        None
    );
    assert_eq!(
        build_diff("", "").exact_row_at_new_line(DiffMode::Inline, 1),
        None
    );
    // An emptied file has no new-side lines: it opens at the top.
    let emptied = build_diff("one\ntwo\n", "");
    for mode in [DiffMode::Inline, DiffMode::Split] {
        assert_eq!(emptied.row_at_new_line(mode, 1), Some(0), "{mode:?}");
        assert_eq!(emptied.exact_row_at_new_line(mode, 1), Some(0), "{mode:?}");
    }
}

#[test]
fn widths_are_measured_in_the_editor_family_with_syntax_weight_and_style() {
    use cosmic::iced::{Font, font};
    let selected = Font {
        family: font::Family::SansSerif,
        ..Font::MONOSPACE
    };
    let bold_italic = Font {
        weight: font::Weight::Bold,
        style: font::Style::Italic,
        ..Font::MONOSPACE
    };
    let key = ShapeKey::new(
        "bold tail",
        &[SyntaxSpan::from_parts(0..4, None, Some(bold_italic))],
        selected,
    );
    assert!(
        key.fonts
            .iter()
            .all(|(_, font)| font.family == selected.family)
    );
    assert_eq!(
        (key.fonts[0].1.weight, key.fonts[0].1.style),
        (font::Weight::Bold, font::Style::Italic)
    );
    assert_eq!(key.fonts[1].1, selected);

    let before = "fn family() { let iii = \"WWWW café\"; }\n";
    let after = "fn family() { let iii = \"WWWW changed café\"; }\n";
    let build = |font| {
        build_document_diff(
            before,
            after,
            Path::new("family.rs"),
            AUTO,
            font,
            &CancellationToken::new(),
        )
        .unwrap()
    };
    let (mono, model) = (build(MONO), build(selected));
    assert_ne!(
        mono.max_line_width, model.max_line_width,
        "the fixture's advances must differ between the families"
    );
    for (palette, extent) in model.max_line_width.into_iter().enumerate() {
        let mut expected = 0.0_f32;
        for row in &model.split_rows {
            for (old, line, text) in [
                (true, row.old_line, model.split_old_text(row)),
                (false, row.new_line, model.split_new_text(row)),
            ] {
                let Some(text) = text else { continue };
                let syntax = model.syntax.line(old, line, palette == 1);
                let mut spans = line_spans(text, &[], syntax, cosmic::iced::Color::TRANSPARENT);
                for span in &mut spans {
                    span.font = Some(span.font.map_or(selected, |styled| Font {
                        family: selected.family,
                        ..styled
                    }));
                }
                expected = expected.max(shaped_spans_width(&spans));
            }
        }
        assert_eq!(extent, expected.ceil() as u32, "palette {palette}");
    }
}

#[test]
fn cached_measurement_matches_every_native_paragraph_in_both_palettes() {
    let before =
        "/*\nlet office = \"ffi 雪 e\u{301}\";\n*/\n\tlet repeated = 42;\n\tlet repeated = 42;\n";
    let after =
        "//\nlet office = \"ffl 雪 e\u{301}\";\n//\n\tlet repeated = 42;\n\tlet repeated = 42;\n";
    let model = build_document_diff(
        before,
        after,
        Path::new("sample.rs"),
        AUTO,
        MONO,
        &CancellationToken::new(),
    )
    .unwrap();
    for dark in [false, true] {
        let mut expected = 0.0_f32;
        for row in &model.split_rows {
            for (old, line, text, changed) in [
                (
                    true,
                    row.old_line,
                    model.split_old_text(row),
                    &row.old_changed,
                ),
                (
                    false,
                    row.new_line,
                    model.split_new_text(row),
                    &row.new_changed,
                ),
            ] {
                if let Some(text) = text {
                    expected = expected.max(shaped_line_width(
                        text,
                        changed,
                        model.syntax.line(old, line, dark),
                    ));
                }
            }
        }
        assert_eq!(
            model.max_line_width[usize::from(dark)],
            expected.ceil() as u32
        );
    }
}

#[test]
fn cancelled_comparison_never_publishes_a_partial_diff() {
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let result = RenderedDiff::from_content(
        DiffContent::Comparison {
            old: crate::repository::DiffSide::Text {
                text: "old\n".into(),
                bytes: 4,
                executable: false,
            },
            new: crate::repository::DiffSide::Text {
                text: "new\n".into(),
                bytes: 4,
                executable: false,
            },
            old_label: "old".into(),
            new_label: "new".into(),
        },
        Path::new("sample.rs"),
        AUTO,
        MONO,
        &cancellation,
    );
    assert!(matches!(result, RenderedDiff::Error(_)));
    assert!(
        highlight_side(
            "let value = 1;",
            Path::new("sample.rs"),
            AUTO,
            &cancellation
        )
        .is_err()
    );
    assert!(
        build_diff_rows(
            &Arc::from("old\n"),
            &Arc::from("new\n"),
            false,
            &cancellation
        )
        .is_err()
    );
    assert!(
        build_document_diff(
            "old\n",
            "new\n",
            Path::new("sample.rs"),
            AUTO,
            MONO,
            &cancellation
        )
        .is_none()
    );
    assert!(
        build_document_diff("", "", Path::new("sample.rs"), AUTO, MONO, &cancellation).is_none()
    );
}

/// The rows a reader sees first are the ones that are later coloured, and
/// nothing goes on colouring rows that nothing shows any more.
#[test]
fn a_plain_comparison_gets_its_colors_later() {
    let side = |text: &str| crate::repository::DiffSide::Text {
        text: text.into(),
        bytes: text.len() as u64,
        executable: false,
    };
    let content = DiffContent::Comparison {
        old: side("fn kept() {}\nlet old = 1;\n"),
        new: side("fn kept() {}\nlet new = \"two\";\n"),
        old_label: "Index".into(),
        new_label: "Working tree".into(),
    };
    let token = CancellationToken::new();
    let path = Path::new("sample.rs");
    let plain = RenderedDiff::plain(content.clone(), AUTO, MONO, false, &token);
    let RenderedDiff::Text { model, .. } = &plain else {
        panic!("text rows")
    };
    assert!(model.syntax.line(true, Some(1), true).is_empty());
    assert!(!model.awaits_colors());
    assert_eq!(
        plain.colored(path, MONO, &token),
        Some(RenderedDiff::from_content(
            content, path, AUTO, MONO, &token
        ))
    );

    let shown = plain.awaiting_colors(7, token.clone());
    let RenderedDiff::Text { model, .. } = &shown else {
        panic!("text rows")
    };
    assert!(model.awaits_colors_of(7) && !model.awaits_colors_of(8));
    let retained = Arc::clone(model);
    drop(shown);
    assert!(!token.is_cancelled());
    drop(retained);
    assert!(token.is_cancelled());
}

#[test]
fn restoring_exact_document_baseline_preserves_unchanged_context() {
    let before = "/* comment\r\n雪 e\u{301}\n*/\r\n\nlast";
    let edited = build_document_diff(
        before,
        "/* changed\n雪 e\u{301}\n*/\n\nlast\n",
        Path::new("sample.rs"),
        AUTO,
        MONO,
        &CancellationToken::new(),
    )
    .unwrap();
    let restored = build_document_diff(
        Arc::clone(&edited.before),
        before,
        Path::new("sample.rs"),
        AUTO,
        MONO,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(restored.is_empty());
    assert!(restored.inline_change_starts.is_empty());
    assert!(restored.split_change_starts.is_empty());
    let expected = ["/* comment", "雪 e\u{301}", "*/", "", "last"];
    assert_eq!(restored.inline_rows.len(), expected.len());
    assert_eq!(restored.split_rows.len(), expected.len());
    for (index, text) in expected.into_iter().enumerate() {
        let line = Some(index as u32 + 1);
        let inline = &restored.inline_rows[index];
        assert_eq!((inline.old_line, inline.new_line), (line, line));
        assert_eq!(restored.inline_text(inline), text);
        assert_eq!(inline.kind, DiffRowKind::Context);
        assert!(inline.changed.is_empty());
        let split = &restored.split_rows[index];
        assert_eq!((split.old_line, split.new_line), (line, line));
        assert_eq!(restored.split_old_text(split), Some(text));
        assert_eq!(restored.split_new_text(split), Some(text));
        assert_eq!(split.kind, DiffRowKind::Context);
        assert!(split.old_changed.is_empty());
        assert!(split.new_changed.is_empty());
    }
}

#[test]
fn cuda_and_named_files_resolve_to_real_bundled_syntax() {
    for (path, source) in [
        (
            "kernel.cu",
            "__global__ void kernel() { int value = 42; } // CUDA",
        ),
        (
            "kernel.CUH",
            "template<class T> __device__ T value(T x) { return x; }",
        ),
        ("CMakeLists.txt", "set(VERSION \"1.0\") # version"),
        (
            "Cargo.lock",
            "[[package]]\nname = \"example\"\nversion = \"1.0.0\"",
        ),
        (".bashrc", "export PATH=\"$HOME/bin:$PATH\" # shell"),
        (".env", "PORT=8080 # service"),
        ("Dockerfile.dev", "FROM alpine\nENV MODE=\"development\""),
        (
            "module.mjs",
            "export const value = \"module\"; // JavaScript",
        ),
        (
            "module.cts",
            "const value: string = \"module\"; // TypeScript",
        ),
    ] {
        let palettes =
            highlight_side(source, Path::new(path), AUTO, &CancellationToken::new()).unwrap();
        for lines in palettes {
            let colors = lines
                .iter()
                .flatten()
                .filter_map(|span| {
                    span.color().map(|color| {
                        [
                            color.r.to_bits(),
                            color.g.to_bits(),
                            color.b.to_bits(),
                            color.a.to_bits(),
                        ]
                    })
                })
                .collect::<std::collections::BTreeSet<_>>();
            assert!(
                colors.len() > 1,
                "{path} must distinguish source tokens in both palettes"
            );
        }
    }
    let source = "template<class T> T value(T input) { return input; }";
    assert_eq!(
        highlight_side(
            source,
            Path::new("kernel.cu"),
            AUTO,
            &CancellationToken::new()
        )
        .unwrap(),
        highlight_side(
            source,
            Path::new("kernel.cpp"),
            AUTO,
            &CancellationToken::new()
        )
        .unwrap(),
        "CUDA's C++ constructs must use the actual bundled C++ grammar",
    );
    assert!(
        highlight_side(
            source,
            Path::new("unknown.unsupported"),
            AUTO,
            &CancellationToken::new()
        )
        .unwrap()[1]
            .iter()
            .flatten()
            .all(|span| span.color().is_none())
    );
}

#[test]
fn diff_syntax_keeps_side_specific_multiline_state_and_change_backgrounds() {
    let before = "/*\nint value = 1;\n*/\nvoid old_kernel() {}\n";
    let after = "// comment\nint value = 1;\n// end\nvoid new_kernel() {}\n";
    let model = build_document_diff(
        before,
        after,
        Path::new("kernel.cu"),
        AUTO,
        MONO,
        &CancellationToken::new(),
    )
    .unwrap();
    let context = model
        .split_rows
        .iter()
        .find(|row| row.old_line == Some(2))
        .unwrap();
    assert_eq!(context.kind, DiffRowKind::Context);
    let color_at = |spans: &[SyntaxSpan], index| {
        spans
            .iter()
            .find(|span| span.range().contains(&index))
            .and_then(|span| span.color())
    };
    for dark in [false, true] {
        let old = model.syntax.line(true, context.old_line, dark);
        let new = model.syntax.line(false, context.new_line, dark);
        assert_ne!(
            color_at(old, 0),
            color_at(new, 0),
            "unchanged text is a comment only on the old side"
        );
        assert!(color_at(old, 0).is_some() && color_at(new, 0).is_some());

        // Every inline row selects its actual source side; split rows use
        // both side maps, even for unchanged text after a delimiter edit.
        for row in &model.inline_rows {
            let row_text = model.inline_text(row);
            let syntax =
                model
                    .syntax
                    .line(row.new_line.is_none(), row.new_line.or(row.old_line), dark);
            let background = cosmic::iced::Color::from_rgba(0.2, 0.8, 0.3, 0.46);
            let spans = line_spans::<()>(row_text, &row.changed, syntax, background);
            let mut offset = 0;
            for span in spans {
                let length = span.text.len();
                if row.changed.iter().any(|range| range.contains(&offset)) {
                    assert_eq!(
                        span.highlight.map(|highlight| highlight.background),
                        Some(background.into()),
                        "intraline background must coexist with syntax foreground"
                    );
                }
                if syntax
                    .iter()
                    .any(|style| style.range().contains(&offset) && style.color().is_some())
                {
                    assert!(span.color.is_some());
                }
                offset += length;
            }
            assert_eq!(
                offset,
                row_text.len(),
                "highlighting must preserve the complete source"
            );
            let width = shaped_line_width(row_text, &row.changed, syntax);
            assert!(width <= model.max_line_width[usize::from(dark)] as f32);
        }
    }
    assert_ne!(
        color_at(model.syntax.line(false, Some(2), false), 0),
        color_at(model.syntax.line(false, Some(2), true), 0),
        "palette changes must select cached matching syntax foregrounds",
    );
}

#[test]
fn unchanged_runs_are_the_context_rows_of_both_layouts() {
    let before: String = (1..=40).map(|line| format!("line {line}\n")).collect();
    let mut after: Vec<String> = (1..=40).map(|line| format!("line {line}\n")).collect();
    after[9] = "changed 10\n".into();
    after.insert(30, "inserted\n".into());
    let model = build_diff(&before, &after.concat());
    assert_eq!(
        model.unchanged_runs(DiffMode::Inline),
        &[0..9, 11..31, 32..42]
    );
    assert_eq!(
        model.unchanged_runs(DiffMode::Split),
        &[0..9, 10..30, 31..41]
    );
    for mode in [DiffMode::Inline, DiffMode::Split] {
        let runs = model.unchanged_runs(mode);
        for row in 0..model.row_count(mode) {
            let kind = match mode {
                DiffMode::Inline => model.inline_rows[row].kind,
                DiffMode::Split => model.split_rows[row].kind,
            };
            assert_eq!(
                runs.iter().any(|run| run.contains(&row)),
                kind == DiffRowKind::Context,
                "{mode:?} row {row}"
            );
        }
    }
    // Run `i` names the same lines in both layouts.
    for (inline, split) in model.unchanged[0].iter().zip(&model.unchanged[1]) {
        assert_eq!(inline.len(), split.len());
        assert_eq!(
            model.inline_rows[inline.start].new_line,
            model.split_rows[split.start].new_line
        );
    }

    let identical = build_diff("a\nb\nc\n", "a\nb\nc\n");
    assert_eq!(identical.unchanged, [vec![0..3], vec![0..3]]);
    assert!(
        build_diff("", "added\n")
            .unchanged
            .iter()
            .all(Vec::is_empty)
    );
}

#[test]
fn line_model_has_correct_numbers_and_kinds() {
    let model = build_diff("one\ntwo\nthree\n", "one\nsecond\nthree\nfour\n");
    assert_eq!(model.additions, 2);
    assert_eq!(model.deletions, 1);
    assert_eq!(model.inline_change_starts, vec![1, 4]);
    let actual: Vec<_> = model
        .inline_rows
        .iter()
        .map(|row| {
            (
                row.old_line,
                row.new_line,
                model.inline_text(row),
                row.kind,
                row.changed.clone(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            (Some(1), Some(1), "one", DiffRowKind::Context, Vec::new()),
            (Some(2), None, "two", DiffRowKind::Deletion, vec![0..3]),
            (None, Some(2), "second", DiffRowKind::Addition, vec![0..6]),
            (Some(3), Some(3), "three", DiffRowKind::Context, Vec::new()),
            (None, Some(4), "four", DiffRowKind::Addition, vec![0..4]),
        ]
    );
    assert_eq!(model.split_change_starts, vec![1, 3]);
    assert_eq!(model.split_rows[1].kind, DiffRowKind::Modification);
    assert_eq!(model.split_rows[1].old_line, Some(2));
    assert_eq!(model.split_rows[1].new_line, Some(2));
}

fn highlighted<'a>(text: &'a str, ranges: &[Range<usize>]) -> Vec<&'a str> {
    ranges.iter().map(|range| &text[range.clone()]).collect()
}

#[test]
fn faint_diff_syntax_remains_readable_over_both_highlight_layers() {
    let themes = [cosmic::Theme::light(), cosmic::Theme::dark()];
    let palettes = themes
        .iter()
        .flat_map(|theme| [DiffPalette::new(theme), DiffPalette::versions(theme)]);
    for palette in palettes {
        for kind in [DiffRowKind::Addition, DiffRowKind::Deletion] {
            let row = palette.row_background(kind);
            let highlight = palette.emphasis(kind);
            let faint = cosmic::iced::Color::from_rgba(0.6, 0.6, 0.6, 0.7);
            for background in [row, highlight] {
                let foreground = readable_diff_color(faint, background);
                assert!(foreground.relative_contrast(background) >= 4.5);
                assert_eq!(readable_diff_color(foreground, background), foreground);
            }
        }
    }
}

#[test]
fn contrast_correction_retains_syntax_hue_instead_of_replacing_it() {
    for background in [
        cosmic::iced::Color::from_rgb8(42, 29, 31),
        cosmic::iced::Color::from_rgb8(251, 231, 233),
    ] {
        let syntax = cosmic::iced::Color::from_rgb8(110, 75, 170);
        let adjusted = readable_diff_color(syntax, background);
        assert!(adjusted.relative_contrast(background) >= 4.5);
        assert_ne!(adjusted, cosmic::iced::Color::WHITE);
        assert_ne!(adjusted, cosmic::iced::Color::BLACK);
        assert!(adjusted.b > adjusted.r && adjusted.r > adjusted.g);
    }
}

#[test]
fn intraline_spans_preserve_unicode_and_separate_changed_words() {
    let before = "\tlet café = \"你好 old\";  // keep";
    let after = "\tlet café = \"你好 new\";  // stay";
    let model = build_diff(&format!("{before}\n"), &format!("{after}\n"));
    let row = &model.split_rows[0];
    assert_eq!(model.split_old_text(row), Some(before));
    assert_eq!(model.split_new_text(row), Some(after));
    assert_eq!(highlighted(before, &row.old_changed), ["old", "keep"]);
    assert_eq!(highlighted(after, &row.new_changed), ["new", "stay"]);
    let unicode = build_diff("café = \"旧🙂\";\n", "café = \"新🙃\";\n");
    let row = &unicode.split_rows[0];
    assert_eq!(
        highlighted(unicode.split_old_text(row).unwrap(), &row.old_changed).concat(),
        "旧🙂"
    );
    assert_eq!(
        highlighted(unicode.split_new_text(row).unwrap(), &row.new_changed).concat(),
        "新🙃"
    );
}

#[test]
fn asymmetric_replacement_keeps_missing_side_empty_and_context_unmarked() {
    let model = build_diff(
        "keep\nvalue = old;\nend\n",
        "keep\nvalue = new;\nextra();\nend\n",
    );
    let replaced = &model.split_rows[1];
    assert_eq!(
        highlighted(
            model.split_old_text(replaced).unwrap(),
            &replaced.old_changed
        ),
        ["old"]
    );
    assert_eq!(
        highlighted(
            model.split_new_text(replaced).unwrap(),
            &replaced.new_changed
        ),
        ["new"]
    );
    let inserted = &model.split_rows[2];
    assert_eq!(inserted.old_text, None);
    assert_eq!(inserted.old_line, None);
    assert!(inserted.old_changed.is_empty());
    assert_eq!(
        highlighted(
            model.split_new_text(inserted).unwrap(),
            &inserted.new_changed
        ),
        ["extra();"]
    );
    assert!(model.split_rows[0].old_changed.is_empty());
    assert!(model.split_rows[3].new_changed.is_empty());
}

#[test]
fn changed_line_alignment_skips_leading_block_insertions_and_deletions() {
    let shorter = "let value = old;\nlet next = old;\n";
    let longer = "audit();\nlet value = new;\nlet next = new;\n";
    for deleting in [false, true] {
        let model = if deleting {
            build_diff(longer, shorter)
        } else {
            build_diff(shorter, longer)
        };
        let leading = &model.split_rows[0];
        assert_eq!(
            leading.kind,
            if deleting {
                DiffRowKind::Deletion
            } else {
                DiffRowKind::Addition
            }
        );
        assert_eq!(
            (leading.old_line, leading.new_line),
            if deleting {
                (Some(1), None)
            } else {
                (None, Some(1))
            }
        );
        assert_eq!(model.split_rows.len(), 3);
        for (index, row) in model.split_rows[1..].iter().enumerate() {
            assert_eq!(
                (row.old_line, row.new_line),
                if deleting {
                    (Some(index as u32 + 2), Some(index as u32 + 1))
                } else {
                    (Some(index as u32 + 1), Some(index as u32 + 2))
                }
            );
            assert_eq!(
                highlighted(model.split_old_text(row).unwrap(), &row.old_changed),
                [if deleting { "new" } else { "old" }]
            );
            assert_eq!(
                highlighted(model.split_new_text(row).unwrap(), &row.new_changed),
                [if deleting { "old" } else { "new" }]
            );
        }
    }
}

#[test]
fn indentation_edits_keep_substantive_line_correspondence() {
    let model = build_diff("\tlet café = 1;\n", "    let café = 1;\n");
    let row = &model.split_rows[0];
    assert_eq!(row.kind, DiffRowKind::Modification);
    assert_eq!(
        highlighted(model.split_old_text(row).unwrap(), &row.old_changed),
        ["\t"]
    );
    assert_eq!(
        highlighted(model.split_new_text(row).unwrap(), &row.new_changed),
        ["    "]
    );
}

#[test]
fn a_long_reindented_block_marks_only_the_indentation_and_the_edit() {
    // Far more lines than can be weighed pair by pair, with the brackets that
    // repeat all over a real block.
    let line = |index: usize| match index % 4 {
        2 => ")".to_owned(),
        3 => "}".to_owned(),
        _ => format!("let value_{index} = compute_{index}(input);"),
    };
    let before: Vec<String> = (0..600).map(line).collect();
    let mut after: Vec<String> = before.iter().map(|line| format!("    {line}")).collect();
    after[300] = "    let value_300 = compute_300(output);".into();
    after.insert(100, "    let added = entirely_new();".into());
    let model = build_diff(
        &format!("{}\n", before.join("\n")),
        &format!("if ready:\n{}\n", after.join("\n")),
    );
    let row = |old_line: usize| {
        model
            .split_rows
            .iter()
            .find(|row| row.old_line == Some(old_line as u32))
            .expect("old line has a row")
    };
    assert_eq!(model.hunks.len(), 1, "one block, not many small ones");
    for index in [0, 1, 298, 301, 596, 597] {
        let row = row(index + 1);
        let new = model.split_new_text(row).expect("paired line");
        assert_eq!(new.trim(), before[index]);
        assert_eq!(highlighted(new, &row.new_changed), ["    "], "line {index}");
        assert!(row.old_changed.is_empty(), "line {index}");
    }
    let edited = row(301);
    let new = model.split_new_text(edited).expect("paired line");
    assert_eq!(highlighted(new, &edited.new_changed), ["    ", "output"]);
    assert_eq!(
        highlighted(&before[300], &edited.old_changed),
        ["input"],
        "the real edit stands out from the new indentation"
    );
    let added = model
        .split_rows
        .iter()
        .find(|row| {
            model
                .split_new_text(row)
                .is_some_and(|text| text.contains("entirely_new"))
        })
        .expect("the added line has a row");
    assert_eq!(added.old_line, None);
}

#[test]
fn unrelated_block_lines_do_not_anchor_on_repeated_spaces_or_punctuation() {
    let model = build_diff(
        "    alpha  ( old );\n    beta  ( stale );\n;;  ,,\n",
        "    gamma  ( fresh );\n    delta  ( modern );\n,,  ;;\n",
    );
    for row in &model.inline_rows {
        let text = model.inline_text(row);
        assert_eq!(highlighted(text, &row.changed), [text]);
    }
    for row in &model.split_rows {
        if let Some(text) = model.split_old_text(row) {
            assert_eq!(highlighted(text, &row.old_changed), [text]);
        }
        if let Some(text) = model.split_new_text(row) {
            assert_eq!(highlighted(text, &row.new_changed), [text]);
        }
    }
}

#[test]
fn whitespace_edits_and_bounded_fallback_are_real_highlights() {
    let mut budget = 4_000_000;
    let (old, new) = intraline_changes("a\t b", "a  b", &mut budget);
    assert_eq!(highlighted("a\t b", &old), ["\t "]);
    assert_eq!(highlighted("a  b", &new), ["  "]);
    let (old, new) = intraline_changes("old café", "new café", &mut 0);
    assert_eq!(highlighted("old café", &old), ["old café"]);
    assert_eq!(highlighted("new café", &new), ["new café"]);
    let long = "界".repeat(4096);
    let (old, new) = intraline_changes(&long, "short", &mut budget);
    assert_eq!(highlighted(&long, &old), [long.as_str()]);
    assert_eq!(highlighted("short", &new), ["short"]);
}

#[test]
fn line_ending_only_changes_have_distinct_visible_rows() {
    let crlf_to_lf = build_diff("same\r\n", "same\n");
    assert_eq!(
        crlf_to_lf.inline_text(&crlf_to_lf.inline_rows[0]),
        "same [CRLF]"
    );
    assert_eq!(
        crlf_to_lf.inline_text(&crlf_to_lf.inline_rows[1]),
        "same [LF]"
    );
    assert_eq!(
        crlf_to_lf.split_old_text(&crlf_to_lf.split_rows[0]),
        Some("same [CRLF]")
    );
    assert_eq!(
        crlf_to_lf.split_new_text(&crlf_to_lf.split_rows[0]),
        Some("same [LF]")
    );

    let missing_newline = build_diff("same\n", "same");
    assert_eq!(
        missing_newline.inline_text(&missing_newline.inline_rows[0]),
        "same [LF]"
    );
    assert_eq!(
        missing_newline.inline_text(&missing_newline.inline_rows[1]),
        "same [no newline]"
    );

    let mixed = build_diff("same\r\nold\n", "same\nnew\n");
    assert!(
        mixed
            .inline_rows
            .iter()
            .any(|row| mixed.inline_text(row) == "same [CRLF]")
    );
    assert!(
        mixed
            .inline_rows
            .iter()
            .any(|row| mixed.inline_text(row) == "same [LF]")
    );

    let shifted = build_diff("same\r\n", "added\nsame\n");
    assert!(
        shifted
            .inline_rows
            .iter()
            .any(|row| shifted.inline_text(row) == "same [CRLF]")
    );
    assert!(
        shifted
            .inline_rows
            .iter()
            .any(|row| shifted.inline_text(row) == "same [LF]")
    );
}

/// A line's new text doesn't hide that the file lost its final newline.
#[test]
fn a_final_newline_that_came_or_went_shows_on_a_changed_line() {
    let texts = |model: &DiffModel| -> Vec<String> {
        model
            .inline_rows
            .iter()
            .map(|row| model.inline_text(row).to_owned())
            .collect()
    };
    for (before, after, shown) in [
        ("a\n", "b", vec!["a", "b [no newline]"]),
        ("a", "b\n", vec!["a [no newline]", "b"]),
        ("a\n", "a\nb", vec!["a", "b [no newline]"]),
        ("a\nb", "a\n", vec!["a", "b [no newline]"]),
        // Neither file has one, or one file has no lines.
        ("a", "b", vec!["a", "b"]),
        ("", "b", vec!["b"]),
        ("a", "", vec!["a"]),
    ] {
        assert_eq!(
            texts(&build_diff(before, after)),
            shown,
            "{before:?} -> {after:?}"
        );
    }
    let split = build_diff("a\n", "a\nb");
    let added = split.split_rows.last().unwrap();
    assert_eq!(split.split_new_text(added), Some("b [no newline]"));
}

/// A file whose every line ending changed says so on all its lines. One that
/// mixes endings says so only where a line's text stayed.
#[test]
fn a_converted_file_shows_its_endings_on_changed_lines() {
    let added = |before, after| {
        let model = build_diff(before, after);
        added_lines(&model)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(added("a\r\nb\r\n", "a\nc\n"), ["a [LF]", "c [LF]"]);
    assert_eq!(added("a\n", "b\r\n"), ["b [CRLF]"]);
    assert_eq!(added("a\r\nb\nc\r\n", "a\r\nb\nd\n"), ["d"]);
    // Ignoring whitespace ignores this too.
    let unspaced = build_unspaced("a\r\nb\r\n", "a\nc\n");
    assert_eq!(added_lines(&unspaced), ["c"]);
}

/// What separates paragraphs for the shaper is drawn, measured and wrapped as
/// a space within the row's one line, and moves no byte after it.
#[test]
fn a_separator_inside_a_line_stays_on_its_row() {
    let palette = DiffPalette::new(&cosmic::Theme::dark());
    let mut measurer = LineMeasurer::default();
    let mut shaper = WorkerShaper::new();
    let mut lines = |text: &str| {
        shaper.shape_spans(text, &[(0..text.len(), MONO)], MONO);
        shaper.buffer.lines.len()
    };
    for (text, drawn) in [
        ("é 10%\rdone", "é 10% done"),
        ("10%\r\u{1b}[Kdone", "10% \u{1b}[Kdone"),
        ("10%\rdone", "10% done"),
        ("a\u{1c}b\u{1d}c\u{1e}d", "a b c d"),
        ("a\u{85}b", "a\u{a0}b"),
        ("a\u{2029}b", "a\u{2007}b"),
    ] {
        let spans = styled_line_spans::<()>(
            text,
            &[],
            &[],
            DiffRowKind::Addition,
            &palette,
            Some(MONO.family),
        );
        let shown: String = spans.iter().map(|span| span.text.as_ref()).collect();
        assert_eq!(shown, drawn);
        assert_eq!(shown.len(), text.len(), "{text:?}");
        assert_eq!(lines(&shown), 1, "{text:?}");
        let (measured, expected) = (
            measurer.width(text, &[], MONO),
            measurer.width(drawn, &[], MONO),
        );
        assert!(
            measured == expected || (measured - expected).abs() < 0.02,
            "{text:?}: {measured} is not {expected}"
        );
    }
    assert_eq!(lines("é 10%\rdone"), 2, "what the row would lose");

    let wrapped = |line: &str| {
        let model = build_diff("", &format!("{line}\n"));
        wrapped_rows(
            &model,
            DiffMode::Inline,
            MONO,
            DIFF_FONT_SIZE,
            80.0,
            false,
            &CancellationToken::new(),
        )
        .expect("not cancelled")
    };
    let rows = wrapped("é several\rwords\u{2029}to wrap");
    assert!(!rows.is_empty());
    assert_eq!(rows, wrapped("é several words\u{2007}to wrap"));
}

#[test]
fn pure_insertion_and_deletion_align_split_gutters() {
    let model = build_diff("a\nb\n", "b\nc\n");
    assert_eq!(model.split_rows[0].old_line, Some(1));
    assert_eq!(model.split_rows[0].new_line, None);
    assert_eq!(model.split_rows[2].old_line, None);
    assert_eq!(model.split_rows[2].new_line, Some(2));
}

/// Only a side that is text — or absent, which is an empty side — becomes
/// rows. Every other side the service can report is passed through as the
/// fact it is, so the surface never draws an empty diff over a file it
/// could not read.
#[test]
fn only_text_and_absent_sides_become_rows() {
    let comparison = |old: DiffSide, new: DiffSide| {
        RenderedDiff::from_content(
            DiffContent::Comparison {
                old,
                new,
                old_label: "old".into(),
                new_label: "new".into(),
            },
            Path::new("sample.txt"),
            AUTO,
            MONO,
            &CancellationToken::new(),
        )
    };
    let text = |text: &str| DiffSide::Text {
        text: text.into(),
        bytes: text.len() as u64,
        executable: false,
    };

    assert!(matches!(
        comparison(text("a\n"), text("b\n")),
        RenderedDiff::Text { .. }
    ));
    assert!(matches!(
        comparison(DiffSide::Absent, text("a\n")),
        RenderedDiff::Text { .. }
    ));
    assert!(matches!(
        comparison(text("a\n"), DiffSide::Absent),
        RenderedDiff::Text { .. }
    ));
    assert!(matches!(
        comparison(DiffSide::Absent, DiffSide::Absent),
        RenderedDiff::Text { .. }
    ));

    for opaque in [
        DiffSide::Binary { bytes: 3 },
        DiffSide::InvalidUtf8 { bytes: 1 },
        DiffSide::Oversize { bytes: u64::MAX },
        DiffSide::Submodule {
            oid: Some(fixture_oid()),
        },
        DiffSide::Submodule { oid: None },
        DiffSide::Symlink {
            target: PathBuf::from("elsewhere"),
        },
        DiffSide::NotRegularFile,
        DiffSide::Unreadable {
            reason: "permission denied".into(),
        },
    ] {
        assert!(
            matches!(
                comparison(opaque.clone(), text("a\n")),
                RenderedDiff::NoText(_)
            ),
            "{opaque:?} must not be diffed as text on the old side"
        );
        assert!(
            matches!(
                comparison(text("a\n"), opaque.clone()),
                RenderedDiff::NoText(_)
            ),
            "{opaque:?} must not be diffed as text on the new side"
        );
    }

    assert!(matches!(
        RenderedDiff::from_content(
            DiffContent::Unmerged {
                base: text("base\n"),
                ours: text("ours\n"),
                theirs: text("theirs\n"),
                worktree: text("merged\n"),
                conflict: None,
            },
            Path::new("sample.txt"),
            AUTO,
            MONO,
            &CancellationToken::new(),
        ),
        RenderedDiff::NoText(DiffContent::Unmerged { .. })
    ));
}

/// A path that could name something outside the worktree is refused before
/// any Git process starts, on either side of a rename.
#[test]
fn an_escaping_path_is_refused_on_either_side() {
    let root = tempdir().unwrap();
    for (path, previous) in [
        (Path::new("../escape.txt"), None),
        (Path::new("/etc/passwd"), None),
        (Path::new(""), None),
        (Path::new("ok.txt"), Some(Path::new("../escape.txt"))),
        (Path::new("ok.txt"), Some(Path::new("nested/../escape.txt"))),
    ] {
        let content = load_repository_diff(
            root.path(),
            path,
            &DiffBasis::IndexToWorktree,
            previous,
            AUTO,
            MONO,
            &CancellationToken::new(),
        );
        assert!(
            matches!(content, RenderedDiff::Error(_)),
            "{path:?} with previous {previous:?} must be refused, got {content:?}"
        );
    }
}

#[test]
fn real_git_fixture_reads_head_and_worktree_without_shell_or_lossy_text() {
    let root = git_fixture();
    fs::write(root.path().join("sample.txt"), "one\ntwo\n").unwrap();
    run_git(root.path(), ["add", "sample.txt"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    fs::write(root.path().join("sample.txt"), "one\nsecond\nthree\n").unwrap();

    let RenderedDiff::Text {
        model,
        old_label,
        new_label,
    } = load_repository_diff(
        root.path(),
        Path::new("sample.txt"),
        &DiffBasis::IndexToWorktree,
        None,
        AUTO,
        MONO,
        &CancellationToken::new(),
    )
    else {
        panic!("fixture should produce a text diff");
    };
    assert_eq!((model.additions, model.deletions), (2, 1));
    assert_eq!(model.inline_rows[1].old_line, Some(2));
    assert_eq!(model.inline_rows[2].new_line, Some(2));
    assert_eq!(
        (old_label.as_str(), new_label.as_str()),
        ("Index", "Working tree")
    );
}

/// Every one of the service's four bases reaches the loader and reads the
/// pair of trees it names.
///
/// `other.txt` is the load-bearing assertion for the branch basis: it
/// exists only on the base branch's tip, so a comparison against that tip
/// would report it deleted. Against the *merge base* it is absent on both
/// sides, which is what a branch review must show.
#[test]
fn every_basis_reads_the_pair_of_trees_it_names() {
    let root = git_fixture();
    fs::write(root.path().join("base.txt"), "one\n").unwrap();
    run_git(root.path(), ["add", "base.txt"]);
    run_git(root.path(), ["commit", "-qm", "base"]);
    run_git(root.path(), ["checkout", "-q", "-b", "feature"]);
    fs::write(root.path().join("base.txt"), "one\ntwo\n").unwrap();
    run_git(root.path(), ["commit", "-qam", "feature"]);
    run_git(root.path(), ["checkout", "-q", "main"]);
    fs::write(root.path().join("other.txt"), "main only\n").unwrap();
    run_git(root.path(), ["add", "other.txt"]);
    run_git(root.path(), ["commit", "-qm", "main only"]);
    run_git(root.path(), ["checkout", "-q", "feature"]);
    // A staged and an unstaged change on top, so all four bases have
    // something distinct to report for the same path.
    fs::write(root.path().join("base.txt"), "one\ntwo\nstaged\n").unwrap();
    run_git(root.path(), ["add", "base.txt"]);
    fs::write(root.path().join("base.txt"), "one\ntwo\nstaged\nworking\n").unwrap();

    let head = revision(root.path(), "HEAD");
    let parent = revision(root.path(), "HEAD^");

    let unstaged = text_diff(root.path(), "base.txt", &DiffBasis::IndexToWorktree, None);
    assert_eq!(unstaged.0.additions, 1);
    assert_eq!(unstaged.0.deletions, 0);
    assert_eq!(
        (unstaged.1.as_str(), unstaged.2.as_str()),
        ("Index", "Working tree")
    );

    let staged = text_diff(root.path(), "base.txt", &DiffBasis::HeadToIndex, None);
    assert_eq!((staged.0.additions, staged.0.deletions), (1, 0));
    assert_eq!((staged.1.as_str(), staged.2.as_str()), ("HEAD", "Index"));

    let merge_base = merge_base(root.path(), "main", "HEAD");
    let branch = DiffBasis::MergeBaseToHead {
        base_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
        head: head.clone(),
        merge_base: merge_base.clone(),
    };
    let compared = text_diff(root.path(), "base.txt", &branch, None);
    // The merge base has `one`; HEAD has `one` and `two`. The staged and
    // working changes are deliberately absent: a committed comparison
    // never reads the index or the worktree.
    assert_eq!((compared.0.additions, compared.0.deletions), (1, 0));
    assert_eq!(compared.0.inline_text(&compared.0.inline_rows[1]), "two");
    let expected_old = format!("main ({})", merge_base.short());
    let expected_new = format!("HEAD ({})", head.short());
    assert_eq!(
        (compared.1.as_str(), compared.2.as_str()),
        (expected_old.as_str(), expected_new.as_str())
    );
    let untouched = text_diff(root.path(), "other.txt", &branch, None);
    assert!(
        untouched.0.is_empty(),
        "a file only the base branch tip has must be absent on both sides of a merge-base comparison, got {:?}",
        untouched.0
    );

    let commit = DiffBasis::CommitToParent {
        oid: head.clone(),
        parent: Some(parent.clone()),
    };
    let committed = text_diff(root.path(), "base.txt", &commit, None);
    assert_eq!((committed.0.additions, committed.0.deletions), (1, 0));
    assert_eq!(committed.0.inline_text(&committed.0.inline_rows[1]), "two");
    assert_eq!(
        (committed.1.as_str(), committed.2.as_str()),
        (parent.short(), head.short())
    );
}

/// A root commit has no parent, so it compares against the empty tree and
/// every one of its lines is an addition.
#[test]
fn a_root_commit_diffs_against_the_empty_tree() {
    let root = git_fixture();
    fs::write(root.path().join("first.txt"), "one\ntwo\n").unwrap();
    run_git(root.path(), ["add", "first.txt"]);
    run_git(root.path(), ["commit", "-qm", "root"]);
    let first = revision(root.path(), "HEAD");

    let (model, old_label, new_label) = text_diff(
        root.path(),
        "first.txt",
        &DiffBasis::CommitToParent {
            oid: first.clone(),
            parent: None,
        },
        None,
    );
    assert_eq!((model.additions, model.deletions), (2, 0));
    assert_eq!(model.inline_rows[0].old_line, None);
    assert_eq!(model.inline_rows[0].new_line, Some(1));
    assert_eq!(
        (old_label.as_str(), new_label.as_str()),
        ("root commit", first.short())
    );
}

/// A conflicted path has no stage 0. Reading that absence as an empty old
/// side would claim the file was added, so the three conflict stages are
/// reported instead of a two-sided diff.
#[test]
fn a_conflicted_path_renders_as_its_three_stages() {
    let root = git_fixture();
    fs::write(root.path().join("conflict.txt"), "base\n").unwrap();
    run_git(root.path(), ["add", "conflict.txt"]);
    run_git(root.path(), ["commit", "-qm", "base"]);
    run_git(root.path(), ["checkout", "-q", "-b", "other"]);
    fs::write(root.path().join("conflict.txt"), "theirs\n").unwrap();
    run_git(root.path(), ["commit", "-qam", "theirs"]);
    run_git(root.path(), ["checkout", "-q", "main"]);
    fs::write(root.path().join("conflict.txt"), "ours\n").unwrap();
    run_git(root.path(), ["commit", "-qam", "ours"]);
    let merge = Command::new("git")
        .arg("-C")
        .arg(root.path())
        .args(["merge", "other"])
        .output()
        .unwrap();
    assert!(!merge.status.success(), "the merge must conflict");

    let content = load_repository_diff(
        root.path(),
        Path::new("conflict.txt"),
        &DiffBasis::IndexToWorktree,
        None,
        AUTO,
        MONO,
        &CancellationToken::new(),
    );
    let RenderedDiff::NoText(DiffContent::Unmerged {
        base,
        ours,
        theirs,
        worktree,
        conflict: Some(_),
    }) = &content
    else {
        panic!("a conflicted path must render as unmerged, got {content:?}");
    };
    assert_eq!(base.text(), Some("base\n"));
    assert_eq!(ours.text(), Some("ours\n"));
    assert_eq!(theirs.text(), Some("theirs\n"));
    // The worktree holds Git's conflict markers, which is neither side.
    assert!(
        worktree.text().is_some_and(|text| text.contains("<<<<<<<")),
        "the worktree stage should hold the conflict markers, got {worktree:?}"
    );
}

#[test]
fn head_lookup_handles_added_renamed_and_prior_symlink_paths() {
    use std::os::unix::fs::symlink;

    let root = git_fixture();
    fs::write(root.path().join("original.txt"), "same\n").unwrap();
    symlink("destination", root.path().join("link")).unwrap();
    run_git(root.path(), ["add", "original.txt", "link"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);

    fs::write(root.path().join("added.txt"), "added\n").unwrap();
    run_git(root.path(), ["add", "added.txt"]);
    let (added, ..) = text_diff(root.path(), "added.txt", &DiffBasis::HeadToIndex, None);
    assert_eq!((added.additions, added.deletions), (1, 0));

    run_git(root.path(), ["mv", "original.txt", "renamed.txt"]);
    let (renamed, ..) = text_diff(
        root.path(),
        "renamed.txt",
        &DiffBasis::HeadToIndex,
        Some(Path::new("original.txt")),
    );
    assert!(
        renamed.is_empty(),
        "a rename should compare against its original HEAD path"
    );

    fs::remove_file(root.path().join("link")).unwrap();
    fs::write(root.path().join("link"), "ordinary file\n").unwrap();
    let content = load_repository_diff(
        root.path(),
        Path::new("link"),
        &DiffBasis::IndexToWorktree,
        None,
        AUTO,
        MONO,
        &CancellationToken::new(),
    );
    let RenderedDiff::NoText(DiffContent::Comparison { old, new, .. }) = &content else {
        panic!("a symlink replaced by a file has no text diff, got {content:?}");
    };
    assert_eq!(
        old,
        &DiffSide::Symlink {
            target: PathBuf::from("destination")
        }
    );
    assert!(matches!(new, DiffSide::Text { .. }));
}

/// A rename is read from its source on the old side for a committed
/// comparison too, not only for the index bases.
#[test]
fn a_committed_rename_reads_the_old_path_on_the_old_side() {
    let root = git_fixture();
    fs::write(root.path().join("old.txt"), "same\n").unwrap();
    run_git(root.path(), ["add", "old.txt"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    run_git(root.path(), ["mv", "old.txt", "new.txt"]);
    run_git(root.path(), ["commit", "-qm", "rename"]);
    let basis = DiffBasis::CommitToParent {
        oid: revision(root.path(), "HEAD"),
        parent: Some(revision(root.path(), "HEAD^")),
    };

    let (renamed, ..) = text_diff(root.path(), "new.txt", &basis, Some(Path::new("old.txt")));
    assert!(
        renamed.is_empty(),
        "the old side must read old.txt, got {renamed:?}"
    );

    // Without the source, the old side is absent and the whole file reads
    // as added — which is exactly why the source has to be carried.
    let (without_source, ..) = text_diff(root.path(), "new.txt", &basis, None);
    assert_eq!((without_source.additions, without_source.deletions), (1, 0));
}

#[test]
fn diff_inputs_have_typed_binary_invalid_utf8_and_symlink_states() {
    use std::os::unix::fs::symlink;

    let root = git_fixture();
    fs::write(root.path().join("binary"), b"a\0b").unwrap();
    fs::write(root.path().join("invalid"), [0xff]).unwrap();
    symlink("binary", root.path().join("link")).unwrap();

    assert_eq!(
        working_side(root.path(), "binary"),
        DiffSide::Binary { bytes: 3 }
    );
    assert_eq!(
        working_side(root.path(), "invalid"),
        DiffSide::InvalidUtf8 { bytes: 1 }
    );
    assert_eq!(
        working_side(root.path(), "link"),
        DiffSide::Symlink {
            target: PathBuf::from("binary")
        }
    );
}

/// A tracked file replaced by a directory is reported as what the worktree
/// now holds, never read as though it were still a file.
#[test]
fn a_tracked_path_replaced_by_a_directory_is_not_a_regular_file() {
    let root = git_fixture();
    fs::write(root.path().join("swapped"), "content\n").unwrap();
    run_git(root.path(), ["add", "swapped"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    fs::remove_file(root.path().join("swapped")).unwrap();
    fs::create_dir(root.path().join("swapped")).unwrap();

    assert_eq!(
        working_side(root.path(), "swapped"),
        DiffSide::NotRegularFile
    );
}

#[test]
fn staged_and_unstaged_bases_preserve_opposing_changes() {
    let root = git_fixture();
    fs::write(root.path().join("opposite.txt"), "head\n").unwrap();
    run_git(root.path(), ["add", "opposite.txt"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    fs::write(root.path().join("opposite.txt"), "staged\n").unwrap();
    run_git(root.path(), ["add", "opposite.txt"]);
    fs::write(root.path().join("opposite.txt"), "head\n").unwrap();

    let (staged, ..) = text_diff(root.path(), "opposite.txt", &DiffBasis::HeadToIndex, None);
    let (unstaged, ..) = text_diff(
        root.path(),
        "opposite.txt",
        &DiffBasis::IndexToWorktree,
        None,
    );
    assert_eq!((staged.additions, staged.deletions), (1, 1));
    assert_eq!((unstaged.additions, unstaged.deletions), (1, 1));
    assert_eq!(staged.inline_text(&staged.inline_rows[0]), "head");
    assert_eq!(staged.inline_text(&staged.inline_rows[1]), "staged");
    assert_eq!(unstaged.inline_text(&unstaged.inline_rows[0]), "staged");
    assert_eq!(unstaged.inline_text(&unstaged.inline_rows[1]), "head");
}

#[test]
fn staged_change_plus_unstaged_deletion_has_two_independent_diffs() {
    let root = git_fixture();
    fs::write(root.path().join("deleted.txt"), "head\n").unwrap();
    run_git(root.path(), ["add", "deleted.txt"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    fs::write(root.path().join("deleted.txt"), "indexed\n").unwrap();
    run_git(root.path(), ["add", "deleted.txt"]);
    fs::remove_file(root.path().join("deleted.txt")).unwrap();

    let (staged, ..) = text_diff(root.path(), "deleted.txt", &DiffBasis::HeadToIndex, None);
    let (unstaged, ..) = text_diff(
        root.path(),
        "deleted.txt",
        &DiffBasis::IndexToWorktree,
        None,
    );
    assert_eq!((staged.additions, staged.deletions), (1, 1));
    assert_eq!((unstaged.additions, unstaged.deletions), (0, 1));
    assert_eq!(unstaged.inline_text(&unstaged.inline_rows[0]), "indexed");
}

#[test]
fn unstaged_deletion_with_missing_parent_has_an_empty_worktree_side() {
    let root = git_fixture();
    fs::create_dir(root.path().join("nested")).unwrap();
    fs::write(root.path().join("nested/deleted.txt"), "indexed\n").unwrap();
    run_git(root.path(), ["add", "nested/deleted.txt"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    fs::remove_dir_all(root.path().join("nested")).unwrap();

    let (unstaged, ..) = text_diff(
        root.path(),
        "nested/deleted.txt",
        &DiffBasis::IndexToWorktree,
        None,
    );
    assert_eq!((unstaged.additions, unstaged.deletions), (0, 1));
    assert_eq!(unstaged.inline_text(&unstaged.inline_rows[0]), "indexed");
}

#[test]
fn unstaged_rename_reads_the_old_index_path() {
    let root = git_fixture();
    fs::write(root.path().join("old.txt"), "same\n").unwrap();
    run_git(root.path(), ["add", "old.txt"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    fs::rename(root.path().join("old.txt"), root.path().join("new.txt")).unwrap();

    let (renamed, ..) = text_diff(
        root.path(),
        "new.txt",
        &DiffBasis::IndexToWorktree,
        Some(Path::new("old.txt")),
    );
    assert!(renamed.is_empty());
}

#[test]
fn staged_deletion_with_untracked_replacement_has_two_bases() {
    let root = git_fixture();
    fs::write(root.path().join("replacement.txt"), "content\n").unwrap();
    run_git(root.path(), ["add", "replacement.txt"]);
    run_git(root.path(), ["commit", "-qm", "initial"]);
    run_git(root.path(), ["rm", "--cached", "-q", "replacement.txt"]);

    let (staged, ..) = text_diff(
        root.path(),
        "replacement.txt",
        &DiffBasis::HeadToIndex,
        None,
    );
    let (unstaged, ..) = text_diff(
        root.path(),
        "replacement.txt",
        &DiffBasis::IndexToWorktree,
        None,
    );
    assert_eq!((staged.additions, staged.deletions), (0, 1));
    assert_eq!((unstaged.additions, unstaged.deletions), (1, 0));
}

/// The rows of a comparison that must be text, with both side labels.
fn text_diff(
    worktree: &Path,
    path: &str,
    basis: &DiffBasis,
    previous_path: Option<&Path>,
) -> (Arc<DiffModel>, String, String) {
    let content = load_repository_diff(
        worktree,
        Path::new(path),
        basis,
        previous_path,
        AUTO,
        MONO,
        &CancellationToken::new(),
    );
    let RenderedDiff::Text {
        model,
        old_label,
        new_label,
    } = content
    else {
        panic!("{path} on {basis:?} should produce a text diff, got {content:?}");
    };
    (model, old_label, new_label)
}

/// The working-tree side of an untracked or replaced path, which the
/// unstaged basis reports as its new side.
fn working_side(worktree: &Path, path: &str) -> DiffSide {
    let content = load_repository_diff(
        worktree,
        Path::new(path),
        &DiffBasis::IndexToWorktree,
        None,
        AUTO,
        MONO,
        &CancellationToken::new(),
    );
    let RenderedDiff::NoText(DiffContent::Comparison { new, .. }) = content else {
        panic!("{path} should have no text diff, got {content:?}");
    };
    new
}

fn revision(root: &Path, revision: &str) -> Oid {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--verify", revision])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git rev-parse {revision} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Oid::parse_object(String::from_utf8(output.stdout).unwrap().trim()).unwrap()
}

fn merge_base(root: &Path, left: &str, right: &str) -> Oid {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["merge-base", left, right])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git merge-base {left} {right} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Oid::parse_object(String::from_utf8(output.stdout).unwrap().trim()).unwrap()
}

fn fixture_oid() -> Oid {
    Oid::parse_object(format!("{}1", "0".repeat(39))).unwrap()
}

fn git_fixture() -> tempfile::TempDir {
    let root = tempdir().unwrap();
    // An explicit initial branch: `main` is named by the branch-comparison
    // tests, and Git's default depends on the host's configuration.
    run_git(root.path(), ["init", "-q", "-b", "main"]);
    run_git(root.path(), ["config", "user.name", "Fixture"]);
    run_git(
        root.path(),
        ["config", "user.email", "fixture@example.invalid"],
    );
    root
}

fn run_git<const N: usize>(root: &Path, args: [&str; N]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
#[test]
#[ignore = "manual diff pipeline benchmark; set CAGENTS_DIFF_BENCH_PATH to a source file"]
fn benchmark_large_source_diff() {
    let path = std::env::var_os("CAGENTS_DIFF_BENCH_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../cagents-ui/src/app.rs"));
    let text = std::fs::read_to_string(&path).unwrap();
    let before: Arc<str> = Arc::from(text.as_str());
    let after: Arc<str> = Arc::from(format!("// inserted header\n{text}"));
    let cancellation = CancellationToken::new();
    for iteration in 0..3 {
        let started = std::time::Instant::now();
        let mut model = build_diff_rows(&before, &after, false, &cancellation).unwrap();
        let rows = started.elapsed();
        model.syntax =
            highlight_comparison_inner(Some(&before), &before, &after, &path, AUTO, &cancellation)
                .unwrap();
        let highlighted = started.elapsed();
        measure_diff(&mut model, MONO, &cancellation).unwrap();
        eprintln!(
            "diff bench {iteration}: {} lines; rows={rows:?}, syntax={:?}, measure={:?}, total={:?}",
            text.lines().count(),
            highlighted - rows,
            started.elapsed() - highlighted,
            started.elapsed()
        );
    }
}
#[test]
fn cached_shaping_runs_match_full_rich_text_including_fonts_and_spaces() {
    use cosmic::iced::{Font, font};
    let mut measurer = LineMeasurer::default();
    let samples = [
        "",
        " ",
        "    ",
        "  leading and trailing  ",
        "( foo",
        "[ foo",
        "\" foo bar\"",
        "if a != b |> c -> d { return foo(); }",
        "a\tb",
        "café = \"日本語\"",
        "let שלום = 2;",
        "combining e\u{301}",
        "ffi => office",
    ];
    for text in samples {
        let split = text
            .char_indices()
            .nth(text.chars().count() / 2)
            .map_or(text.len(), |(index, _)| index);
        for font in [
            None,
            Some(Font {
                weight: font::Weight::Bold,
                ..Font::MONOSPACE
            }),
            Some(Font {
                style: font::Style::Italic,
                ..Font::MONOSPACE
            }),
        ] {
            let syntax = vec![
                SyntaxSpan::from_parts(0..split, None, font),
                SyntaxSpan::from_parts(split..text.len(), None, None),
            ];
            let changed = vec![0..split];
            let native = shaped_line_width(text, &changed, &syntax);
            let cached = measurer.width(text, &syntax, MONO);
            // Darwin's native paragraph can report an unbounded width
            // for some glyph runs. The cached path must agree there too.
            #[cfg(target_os = "macos")]
            if native == f32::INFINITY {
                assert_eq!(cached, native, "{text:?}, font {font:?}");
                continue;
            }
            assert!(
                (native - cached).abs() < 0.02,
                "{text:?}: native {native}, cached {cached}, font {font:?}"
            );
        }
    }
}

#[test]
fn reused_syntax_preserves_multiline_parser_state_and_line_endings() {
    for (before, after) in [
        (
            "fn main() {\n    run();\n}\n",
            "// header\nfn main() {\n    run();\n}\n",
        ),
        ("let a = 1;\nrun();\n", "/*\nrun();\n"),
        ("/* comment */\nrun();\n", "/* comment\nrun();\n"),
        ("let a = 1;\nrun();\n", "let a = 2;\nrun();\n"),
        ("first\nsecond\nthird", "second\nthird"),
        ("same\r\nlast", "same\nlast\n"),
        ("", "new\n"),
        ("old\n", ""),
        ("same", "same"),
    ] {
        let cancellation = CancellationToken::new();
        let result =
            highlight_comparison(before, after, Path::new("sample.rs"), AUTO, &cancellation)
                .unwrap();
        assert_eq!(
            result.to_side_lines(true),
            highlight_side(before, Path::new("sample.rs"), AUTO, &cancellation).unwrap(),
            "old side {before:?}"
        );
        assert_eq!(
            result.to_side_lines(false),
            highlight_side(after, Path::new("sample.rs"), AUTO, &cancellation).unwrap(),
            "new side {after:?}"
        );
    }
}

#[test]
fn baseline_syntax_highlight_is_computed_once_and_reused_across_edits() {
    // Build a unique multi-checkpoint Rust source (> 3 * BASELINE_CHECKPOINT_STRIDE lines)
    // so checkpoint seeking, prefix reuse, and suffix reuse are all exercised.
    let line_count = BASELINE_CHECKPOINT_STRIDE * 3 + 37;
    let mut lines: Vec<String> = (0..line_count)
        .map(|i| {
            format!("pub fn unique_baseline_fn_{i}(x: usize) -> usize {{ x + {i} }} // c{i}\n")
        })
        .collect();
    let before: Arc<str> = Arc::from(lines.concat());
    let path = Path::new("baseline_reuse_test.rs");
    let cancellation = CancellationToken::new();

    let builds_before = baseline_highlight_build_count();
    let mut after_first = lines.clone();
    after_first[BASELINE_CHECKPOINT_STRIDE + 19] =
        "pub fn edited_once(x: usize) -> usize { x * 2 }\n".into();
    let after_first_text = after_first.concat();
    let first = build_document_diff(
        Arc::clone(&before),
        after_first_text.as_str(),
        path,
        AUTO,
        MONO,
        &cancellation,
    )
    .unwrap();
    let builds_after_first = baseline_highlight_build_count();
    assert_eq!(
        builds_after_first - builds_before,
        1,
        "initial build must highlight the baseline once"
    );

    // Second edit at a different checkpoint bucket, keeping `first` alive
    // (just like `RepositoryRuntime::diffs` retains the live model).
    lines[BASELINE_CHECKPOINT_STRIDE * 2 + 5] =
        "/* block comment opened */\npub fn edited_twice() -> &'static str { \"ok\" }\n".into();
    let after_second_text = lines.concat();
    let second = build_document_diff(
        Arc::clone(&before),
        after_second_text.as_str(),
        path,
        AUTO,
        MONO,
        &cancellation,
    )
    .unwrap();
    assert_eq!(
        baseline_highlight_build_count(),
        builds_after_first,
        "subsequent edits against the same baseline must reuse cached baseline syntax"
    );
    assert!(
        Arc::ptr_eq(
            first.syntax.old.as_ref().unwrap(),
            second.syntax.old.as_ref().unwrap(),
        ),
        "reused baseline must share the exact same Arc<CachedBaseline>"
    );
    assert_eq!(
        second.syntax.to_side_lines(false),
        highlight_side(&after_second_text, path, AUTO, &cancellation).unwrap(),
        "checkpointed incremental highlight must match full reparse"
    );
    // Opening a multiline comment in the middle must still reparse the suffix accurately.
    let mut after_comment = after_first;
    after_comment[BASELINE_CHECKPOINT_STRIDE + 19] = "/* unclosed comment\n".into();
    let after_comment_text = after_comment.concat();
    let third = build_document_diff(
        Arc::clone(&before),
        after_comment_text.as_str(),
        path,
        AUTO,
        MONO,
        &cancellation,
    )
    .unwrap();
    assert_eq!(
        baseline_highlight_build_count(),
        builds_after_first,
        "multiline comment edit still reuses the baseline cache"
    );
    assert_eq!(
        third.syntax.to_side_lines(false),
        highlight_side(&after_comment_text, path, AUTO, &cancellation).unwrap(),
        "unclosed multiline comment must reparse the suffix to match full highlight"
    );
}

#[test]
fn compact_span_and_row_storage_match_rendered_output_without_context_copies() {
    assert!(
        std::mem::size_of::<SyntaxSpan>() <= 16,
        "SyntaxSpan must stay compact (<= 16 bytes), got {}",
        std::mem::size_of::<SyntaxSpan>()
    );
    assert!(
        std::mem::size_of::<DiffLineText>() <= 16,
        "DiffLineText must stay compact (<= 16 bytes), got {}",
        std::mem::size_of::<DiffLineText>()
    );
    let before = "fn keep_a() -> i32 { 1 }\nlet value = old_name;\nfn keep_b() {}\n";
    let after = "fn keep_a() -> i32 { 1 }\nlet value = new_name;\nfn keep_b() {}\n";
    let model = build_document_diff(
        before,
        after,
        Path::new("compact.rs"),
        AUTO,
        MONO,
        &CancellationToken::new(),
    )
    .unwrap();

    // Zero owned String allocations for unchanged context lines or ordinary edits.
    for row in &model.inline_rows {
        assert!(
            !matches!(row.text, DiffLineText::Owned(_)),
            "ordinary row text should slice before/after rather than allocate: {row:?}"
        );
    }
    for row in &model.split_rows {
        assert!(
            !matches!(row.old_text, Some(DiffLineText::Owned(_))),
            "split old_text should slice before rather than allocate: {row:?}"
        );
        assert!(
            !matches!(row.new_text, Some(DiffLineText::Owned(_))),
            "split new_text should slice after rather than allocate: {row:?}"
        );
    }

    // Verify compact SyntaxSpan produces identical rendered spans and colors.
    let dark_palette = DiffPalette::new(&cosmic::Theme::dark());
    let light_palette = DiffPalette::new(&cosmic::Theme::light());
    let expected_after = highlight_side(
        after,
        Path::new("compact.rs"),
        AUTO,
        &CancellationToken::new(),
    )
    .unwrap();
    for (dark, palette) in [(false, &light_palette), (true, &dark_palette)] {
        for row in &model.inline_rows {
            if let Some(new_line) = row.new_line {
                let text = model.inline_text(row);
                let compact_spans = styled_line_spans::<()>(
                    text,
                    &row.changed,
                    model.syntax.line(false, Some(new_line), dark),
                    row.kind,
                    palette,
                    Some(MONO.family),
                );
                let full_spans = styled_line_spans::<()>(
                    text,
                    &row.changed,
                    &expected_after[usize::from(dark)][new_line as usize - 1],
                    row.kind,
                    palette,
                    Some(MONO.family),
                );
                assert_eq!(compact_spans.len(), full_spans.len());
                for (a, b) in compact_spans.iter().zip(&full_spans) {
                    assert_eq!(a.text.as_ref(), b.text.as_ref());
                    assert_eq!(a.color, b.color);
                    assert_eq!(a.font, b.font);
                    assert_eq!(a.highlight, b.highlight);
                }
            }
        }
    }
}

#[test]
fn worker_measurement_matches_native_and_never_takes_global_font_write_lock() {
    use cosmic::iced::{Font, advanced::graphics::text as graphics_text, font};

    // Prime the snapshotted font database once, as the first measurement does.
    let _ = DiffFonts::current();

    // Hold a shared read lock on iced's global font_system across the entire
    // measurement pass: any call to `font_system().write()` would deadlock.
    let _global_read_guard = graphics_text::font_system()
        .read()
        .expect("global font system read lock");

    let before = "fn ascii_line() -> usize { let x = 1 + 2; x }\nlet unicode = \"café 日本語 e\u{301}\";\n\tlet tabbed = \"ffi != -> =>\";\n";
    let after = "fn ascii_line() -> usize { let x = 1 + 2 + 3 + 4; x }\nlet unicode = \"café 日本語 e\u{301} edited\";\n\tlet tabbed = \"ffl == === |>\";\n";

    let proportional = Font {
        family: font::Family::SansSerif,
        ..Font::MONOSPACE
    };

    let mut models = Vec::new();
    for font_choice in [MONO, proportional] {
        let model = build_document_diff(
            before,
            after,
            Path::new("lock_free.rs"),
            AUTO,
            font_choice,
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(model.max_line_width[0] > 0);
        assert!(model.max_line_width[1] > 0);
        models.push((font_choice, model));
    }

    // Release the global read lock before calling iced's reference Paragraph
    // shaper (which takes `font_system().write()`).
    drop(_global_read_guard);

    for (font_choice, model) in models {
        for dark in [false, true] {
            let mut expected = 0.0_f32;
            for row in &model.split_rows {
                for (old, line, text) in [
                    (true, row.old_line, model.split_old_text(row)),
                    (false, row.new_line, model.split_new_text(row)),
                ] {
                    let Some(text) = text else { continue };
                    let syntax = model.syntax.line(old, line, dark);
                    let mut spans =
                        line_spans::<()>(text, &[], syntax, cosmic::iced::Color::TRANSPARENT);
                    for span in &mut spans {
                        span.font = Some(span.font.map_or(font_choice, |styled| Font {
                            family: font_choice.family,
                            ..styled
                        }));
                    }
                    expected = expected.max(shaped_spans_width(&spans));
                }
            }
            assert_eq!(
                model.max_line_width[usize::from(dark)],
                expected.ceil() as u32,
                "worker measurement must match native Paragraph width for {font_choice:?} dark={dark}"
            );
        }
    }
}

#[test]
fn diff_added_source_lines_matches_full_diff_without_syntax_work() {
    let before = "one\ntwo\nthree\nfour\n";
    let after = "one\ntwo_edited\nadded\nthree\nfour\nfive\n";
    let builds = baseline_highlight_build_count();
    let additions = diff_added_source_lines(before, after, &CancellationToken::new()).unwrap();
    assert_eq!(
        baseline_highlight_build_count(),
        builds,
        "gutter-only diff must not invoke syntax highlighting"
    );
    let full = build_diff(before, after);
    let expected: Vec<usize> = full
        .inline_rows
        .iter()
        .filter_map(|row| {
            (row.kind == DiffRowKind::Addition)
                .then_some(row.new_line.map(|line| line as usize - 1))
                .flatten()
        })
        .collect();
    assert_eq!(additions, expected);
}

#[test]
fn baseline_cache_releases_weak_text_on_drop_and_clears_dead_text_refs() {
    let content = "pub fn baseline_weak_release_regression_unique_marker() -> usize {\n    42\n}\n";
    let hash = blake3::hash(content.as_bytes());
    let path = Path::new("weak_release.rs");
    let cancellation = CancellationToken::new();

    // 1. Dropping the last DiffModel immediately prunes the cache entry so
    // `before`'s Weak<str> is released and does not retain ArcInner<str>.
    let before_1: Arc<str> = Arc::from(content);
    let model_1 = build_document_diff(
        Arc::clone(&before_1),
        "pub fn baseline_weak_release_regression_unique_marker() -> usize {\n    43\n}\n",
        path,
        AUTO,
        MONO,
        &cancellation,
    )
    .unwrap();
    assert_eq!(
        Arc::weak_count(&before_1),
        1,
        "live cached baseline tracks before_1 via a single Weak<str>"
    );
    drop(model_1);
    assert_eq!(
        Arc::weak_count(&before_1),
        0,
        "dropping the last DiffModel must immediately release the cached Weak<str>"
    );

    // 2. If a baseline stays alive via DiffSyntax while its original `Arc<str>`
    // drops, a lookup clears the dead Weak<str> instead of pinning dead bytes,
    // and subsequent hits do not overwrite a live Weak<str> with a transient one.
    let before_a: Arc<str> = Arc::from(content);
    let model_a = build_document_diff(
        Arc::clone(&before_a),
        "pub fn baseline_weak_release_regression_unique_marker() -> usize {\n    44\n}\n",
        path,
        AUTO,
        MONO,
        &cancellation,
    )
    .unwrap();
    let kept_syntax = model_a.syntax.clone();
    drop(model_a);
    drop(before_a);

    // Lookup without an Arc<str> still reuses the baseline and clears the dead weak ref.
    let token = syntax_token(path);
    let (reused, _) = lookup_cached_baseline(None, content, &token, AUTO);
    assert!(Arc::ptr_eq(
        kept_syntax.old.as_ref().unwrap(),
        reused.as_ref().unwrap(),
    ));
    drop(reused);
    {
        let cache = BASELINE_SYNTAX_CACHE.lock().unwrap();
        let entry = cache
            .iter()
            .find(|entry| entry.hash == hash && entry.len == content.len())
            .expect("cached baseline entry still alive via kept_syntax");
        assert!(
            entry.text.is_none(),
            "lookup must clear dead Weak<str> when original before Arc has dropped"
        );
    }

    // Re-attaching a fresh Arc<str> works and a third Arc<str> does not overwrite it.
    let before_b: Arc<str> = Arc::from(content);
    let model_b = build_document_diff(
        Arc::clone(&before_b),
        "pub fn baseline_weak_release_regression_unique_marker() -> usize {\n    46\n}\n",
        path,
        AUTO,
        MONO,
        &cancellation,
    )
    .unwrap();
    assert_eq!(Arc::weak_count(&before_b), 1);

    let before_c: Arc<str> = Arc::from(content);
    let model_c = build_document_diff(
        Arc::clone(&before_c),
        "pub fn baseline_weak_release_regression_unique_marker() -> usize {\n    47\n}\n",
        path,
        AUTO,
        MONO,
        &cancellation,
    )
    .unwrap();
    assert_eq!(
        Arc::weak_count(&before_b),
        1,
        "live Weak<str> stays attached instead of churn-replacing it"
    );
    assert_eq!(
        Arc::weak_count(&before_c),
        0,
        "transient before_c must not be retained while before_b is live"
    );

    drop(model_c);
    drop(model_b);
    drop(kept_syntax);
    assert_eq!(
        Arc::weak_count(&before_b),
        0,
        "dropping all holders of the baseline must release before_b's Weak<str>"
    );
}

#[test]
fn ascii_monospace_width_clamps_empty_past_eof_and_overlapping_spans() {
    use cosmic::iced::{Font, font};

    let bold = Font {
        weight: font::Weight::Bold,
        ..MONO
    };
    let italic = Font {
        style: font::Style::Italic,
        ..MONO
    };
    let text = "fn alpha(beta: usize) -> usize { beta + 1 }";
    let cases: &[(&str, Vec<SyntaxSpan>)] = &[
        (
            "empty span after gap",
            vec![
                SyntaxSpan::from_parts(4..4, None, Some(bold)),
                SyntaxSpan::from_parts(10..10, None, Some(italic)),
            ],
        ),
        (
            "past-eof clamped spans",
            vec![
                SyntaxSpan::from_parts(30..999, None, Some(bold)),
                SyntaxSpan::from_parts(999..1024, None, Some(italic)),
            ],
        ),
        (
            "overlapping spans",
            vec![
                SyntaxSpan::from_parts(0..10, None, Some(bold)),
                SyntaxSpan::from_parts(4..16, None, Some(italic)),
                SyntaxSpan::from_parts(2..8, None, Some(bold)),
            ],
        ),
        (
            "combined empty, overlapping, and past-eof",
            vec![
                SyntaxSpan::from_parts(3..3, None, Some(bold)),
                SyntaxSpan::from_parts(3..12, None, Some(bold)),
                SyntaxSpan::from_parts(6..18, None, Some(italic)),
                SyntaxSpan::from_parts(25..25, None, Some(italic)),
                SyntaxSpan::from_parts(32..500, None, Some(bold)),
            ],
        ),
    ];

    let mut measurer = LineMeasurer::default();
    for (label, spans) in cases {
        let measured = measurer.width(text, spans, MONO);
        let native = shaped_line_width(text, &[], spans);
        let exact = measurer.shape_exact(text, spans, MONO);
        assert!(
            (measured - native).abs() < 0.05,
            "{label}: LineMeasurer::width ({measured}) diverged from shaped_line_width ({native})"
        );
        assert!(
            (measured - exact).abs() < 0.05,
            "{label}: LineMeasurer::width ({measured}) diverged from ShapeKey::native_width ({exact})"
        );
    }
}

#[test]
fn context_sides_share_syntax_rejects_zero_line_numbers() {
    let model = build_document_diff(
        "fn a() {}\nfn b() {}\n",
        "fn a() {}\nfn c() {}\n",
        Path::new("zero_line.rs"),
        AUTO,
        MONO,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(!model.syntax.context_sides_share_syntax(Some(0), Some(1)));
    assert!(!model.syntax.context_sides_share_syntax(Some(1), Some(0)));
    assert!(!model.syntax.context_sides_share_syntax(Some(0), Some(0)));
    assert!(model.syntax.context_sides_share_syntax(Some(1), Some(1)));
}

#[test]
#[ignore = "50k-line Rust file timing and memory benchmark; run with --ignored --nocapture"]
fn benchmark_50k_line_rust_diff_timing_and_memory() {
    let lines: Vec<String> = (0..50_000)
        .map(|i| {
            format!(
                "pub fn bench_handler_{i:05}(input: usize, acc: &mut Vec<usize>) -> usize {{ let v = input.wrapping_add({i}); acc.push(v); v }} // line {i}\n"
            )
        })
        .collect();
    let before: Arc<str> = Arc::from(lines.concat());
    let mut edited = lines.clone();
    edited[25_000] = "pub fn bench_handler_25000(input: usize, acc: &mut Vec<usize>) -> usize { let v = input.wrapping_mul(3); acc.push(v); v } // edited\n".into();
    let after: Arc<str> = Arc::from(edited.concat());
    let path = Path::new("bench_50k.rs");
    let cancellation = CancellationToken::new();

    // 1. Gutter-only diff (Edit surface fast path)
    let t0 = std::time::Instant::now();
    let gutter = diff_added_source_lines(&before, &after, &cancellation).unwrap();
    let gutter_ms = t0.elapsed().as_secs_f64() * 1e3;
    assert_eq!(gutter, vec![25_000]);

    // 2. Cold full diff (populates baseline syntax cache)
    let t1 = std::time::Instant::now();
    let cold = build_document_diff(
        Arc::clone(&before),
        Arc::clone(&after),
        path,
        AUTO,
        MONO,
        &cancellation,
    )
    .unwrap();
    let cold_ms = t1.elapsed().as_secs_f64() * 1e3;

    // 3. Incremental edit diff (reuses cached baseline syntax + lock-free monospace width)
    edited[25_001] = "pub fn bench_handler_25001_v2(x: usize) -> usize { x + 42 }\n".into();
    let after2: Arc<str> = Arc::from(edited.concat());
    let t2 = std::time::Instant::now();
    let warm = build_document_diff(
        Arc::clone(&before),
        Arc::clone(&after2),
        path,
        AUTO,
        MONO,
        &cancellation,
    )
    .unwrap();
    let warm_ms = t2.elapsed().as_secs_f64() * 1e3;

    // Compute exact heap bytes owned by the DiffModel's rows & syntax.
    let inline_bytes = warm.inline_rows.capacity() * std::mem::size_of::<InlineDiffRow>();
    let split_bytes = warm.split_rows.capacity() * std::mem::size_of::<SplitDiffRow>();
    let owned_line_bytes: usize = warm
        .inline_rows
        .iter()
        .filter_map(|row| match &row.text {
            DiffLineText::Owned(s) => Some(s.capacity()),
            _ => None,
        })
        .sum();
    let old_syntax_bytes = warm.syntax.old.as_ref().map_or(0, |b| {
        let light = b.lines.light.spans.capacity() * std::mem::size_of::<SyntaxSpan>()
            + b.lines.light.offsets.capacity() * std::mem::size_of::<u32>();
        let dark = b.lines.dark.as_ref().map_or(0, |d| {
            d.spans.capacity() * std::mem::size_of::<SyntaxSpan>()
                + d.offsets.capacity() * std::mem::size_of::<u32>()
        });
        light + dark
    });
    let new_syntax_bytes = match &warm.syntax.new {
        DiffSyntaxNew::SameAsOld => 0,
        DiffSyntaxNew::Patched { middle, .. } => {
            let light = middle.light.spans.capacity() * std::mem::size_of::<SyntaxSpan>()
                + middle.light.offsets.capacity() * std::mem::size_of::<u32>();
            let dark = middle.dark.as_ref().map_or(0, |d| {
                d.spans.capacity() * std::mem::size_of::<SyntaxSpan>()
                    + d.offsets.capacity() * std::mem::size_of::<u32>()
            });
            light + dark
        }
    };
    let total_mib = (before.len()
        + after2.len()
        + inline_bytes
        + split_bytes
        + owned_line_bytes
        + old_syntax_bytes
        + new_syntax_bytes) as f64
        / (1024.0 * 1024.0);
    eprintln!(
        "50k Rust diff bench: gutter={gutter_ms:.2}ms, cold_full={cold_ms:.2}ms, warm_edit={warm_ms:.2}ms | \
             rows={:.2}MiB (owned_strings={owned_line_bytes}B), old_syntax={:.2}MiB, new_syntax={:.4}MiB, total_model={total_mib:.2}MiB",
        (inline_bytes + split_bytes) as f64 / (1024.0 * 1024.0),
        old_syntax_bytes as f64 / (1024.0 * 1024.0),
        new_syntax_bytes as f64 / (1024.0 * 1024.0),
    );
    drop(cold);
    assert_eq!(warm.additions, 2);
    assert_eq!(warm.deletions, 2);
}

#[test]
fn color_diff_shares_rows_allocation_with_plain_diff() {
    let cancel = CancellationToken::new();
    let before: Arc<str> = Arc::from("fn a() -> usize { 1 }\nfn b() -> usize { 2 }\n");
    let after: Arc<str> = Arc::from("fn a() -> usize { 1 }\nfn b() -> usize { 3 }\n");
    let plain = build_plain_diff(
        Arc::clone(&before),
        Arc::clone(&after),
        AUTO,
        MONO,
        false,
        &cancel,
    )
    .expect("plain diff");
    let colored = color_diff(&plain, Path::new("lib.rs"), MONO, &cancel).expect("colored diff");
    assert!(
        Arc::ptr_eq(&plain.rows, &colored.rows),
        "color_diff should share DiffRows behind Arc without cloning rows"
    );
    assert!(Arc::ptr_eq(&plain.before, &colored.before));
    assert!(Arc::ptr_eq(&plain.after, &colored.after));
    assert_eq!(colored.measured_font, Some(MONO));
}

#[test]
fn wrapped_rows_short_circuits_when_widest_line_fits_and_wraps_when_narrow() {
    let cancel = CancellationToken::new();
    let before = "short line\nanother short line\n";
    let after = "short line\na slightly longer edited line here\n";
    let model = build_diff(before, after);
    assert_eq!(model.measured_font, Some(MONO));
    let wide = model.max_line_width[0] as f32 + 32.0;
    for mode in [DiffMode::Inline, DiffMode::Split] {
        let none = wrapped_rows(&model, mode, MONO, DIFF_FONT_SIZE, wide, false, &cancel)
            .expect("not cancelled");
        assert!(none.is_empty(), "{mode:?} fits within {wide}");

        let narrow = wrapped_rows(&model, mode, MONO, DIFF_FONT_SIZE, 60.0, false, &cancel)
            .expect("not cancelled");
        assert!(
            !narrow.is_empty(),
            "{mode:?} should wrap lines at 60px width"
        );
        // Unmeasured models (like `compare_text`) must still wrap accurately.
        let unmeasured = compare_text(before, after);
        assert_eq!(unmeasured.measured_font, None);
        let unmeasured_narrow = wrapped_rows(
            &unmeasured,
            mode,
            MONO,
            DIFF_FONT_SIZE,
            60.0,
            false,
            &cancel,
        )
        .expect("not cancelled");
        assert_eq!(unmeasured_narrow, narrow);
    }
}
