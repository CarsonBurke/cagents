use super::*;
use crate::diff_view::build_diff;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const BEFORE: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n";
const AFTER: &str = "one\nTWO\nTHREE\nfour\nfive\nsix\nseven\neight\nnine\nten\nELEVEN\nELEVEN AND A HALF\ntwelve\n";

/// `before` once Git has applied `patch` to it under `path`.
fn applied(path: &Path, before: Option<&str>, patch: &str) -> Option<String> {
    use std::io::Write as _;
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join(path);
    if let Some(before) = before {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, before).unwrap();
    }
    let mut git = Command::new("git")
        .args([
            "-c",
            "core.autocrlf=false",
            "apply",
            "--whitespace=nowarn",
            "-",
        ])
        .current_dir(folder.path())
        .env("GIT_CEILING_DIRECTORIES", folder.path().parent().unwrap())
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    git.stdin
        .take()
        .unwrap()
        .write_all(patch.as_bytes())
        .unwrap();
    let output = git.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{patch}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read_to_string(file).ok()
}

fn rows_of(model: &DiffModel, texts: &[&str]) -> Range<usize> {
    let at = |text: &str| {
        model
            .inline_rows
            .iter()
            .position(|row| model.line_text(&row.text) == text)
            .unwrap()
    };
    at(texts[0])..at(texts[texts.len() - 1]) + 1
}

fn patched(before: &str, after: &str, texts: &[&str]) -> Option<String> {
    let model = build_diff(before, after);
    let path = Path::new("src/list.txt");
    let patch = Lines::new(&model, DiffMode::Inline, rows_of(&model, texts)).patch(path, path)?;
    applied(path, Some(before), &patch)
}

#[test]
fn a_patch_of_everything_makes_the_new_version() {
    for (before, after) in [
        (BEFORE, AFTER),
        (AFTER, BEFORE),
        ("a\r\nb\r\n", "a\nb\r\nc\r\n"),
        ("a\nb", "a\nc"),
        ("a\nb\n", "a\nb"),
        ("a\nb", "a\nb\nc\n"),
        ("a\n", "b\na\n"),
    ] {
        let model = build_diff(before, after);
        let path = Path::new("list.txt");
        for mode in [DiffMode::Inline, DiffMode::Split] {
            let patch = Lines::new(&model, mode, 0..usize::MAX)
                .patch(path, path)
                .unwrap();
            assert_eq!(
                applied(path, Some(before), &patch).as_deref(),
                Some(after),
                "{mode:?}\n{patch}"
            );
        }
    }
}

/// Part of a change still applies, and changes only what was selected.
#[test]
fn a_patch_of_some_lines_leaves_the_others_as_they_were() {
    let two = patched(BEFORE, AFTER, &["two"]).unwrap();
    assert_eq!(two, BEFORE.replace("two\n", ""));
    let added = patched(BEFORE, AFTER, &["TWO"]).unwrap();
    assert_eq!(added, BEFORE.replace("three\n", "three\nTWO\n"));
    let later = patched(BEFORE, AFTER, &["eleven", "ELEVEN"]).unwrap();
    assert_eq!(later, BEFORE.replace("eleven\n", "ELEVEN\n"));
    assert_eq!(patched(BEFORE, AFTER, &["five", "six"]), None);
}

/// Changes far apart are blocks of their own, each with the lines around it.
#[test]
fn a_patch_leaves_out_the_lines_between_distant_changes() {
    let model = build_diff(BEFORE, AFTER);
    let path = Path::new("list.txt");
    let patch = Lines::new(&model, DiffMode::Inline, 0..model.inline_rows.len())
        .patch(path, path)
        .unwrap();
    assert!(
        patch.ends_with(
            "@@ -1,6 +1,6 @@\n one\n-two\n-three\n+TWO\n+THREE\n four\n five\n six\n\
             @@ -8,5 +8,6 @@\n eight\n nine\n ten\n-eleven\n+ELEVEN\n+ELEVEN AND A HALF\n twelve\n"
        ),
        "{patch}"
    );
}

/// A line kept at the end of a file without a final newline needs one once
/// something follows it.
#[test]
fn a_line_added_after_an_unended_one_ends_it() {
    assert_eq!(
        patched("a\nb", "a\nc\nd", &["c"]).as_deref(),
        Some("a\nb\nc\n")
    );
}

#[test]
fn files_that_come_and_go_say_so() {
    let path = PathBuf::from("a folder/new \"file\".txt");
    let mut model = build_diff("", "one\ntwo\n");
    model.absent = [true, false];
    let patch = Lines::new(&model, DiffMode::Inline, 0..1)
        .patch(&path, &path)
        .unwrap();
    assert!(patch.contains("--- /dev/null\n"));
    assert_eq!(applied(&path, None, &patch).as_deref(), Some("one\n"));

    let path = PathBuf::from("a folder/old.txt");
    let mut model = build_diff("one\ntwo\n", "");
    model.absent = [false, true];
    let whole = Lines::new(&model, DiffMode::Inline, 0..2)
        .patch(&path, &path)
        .unwrap();
    assert!(whole.contains("+++ /dev/null\n"));
    assert_eq!(applied(&path, Some("one\ntwo\n"), &whole), None);
    // Some of its lines aren't the file's deletion.
    let part = Lines::new(&model, DiffMode::Inline, 0..1)
        .patch(&path, &path)
        .unwrap();
    assert_eq!(
        applied(&path, Some("one\ntwo\n"), &part).as_deref(),
        Some("two\n")
    );
}

/// A script that can be run still can once its patch is applied.
#[test]
fn a_file_that_comes_or_goes_keeps_its_mode() {
    let path = Path::new("run.sh");
    let patch = |before: &str, after: &str, absent: [bool; 2], executable: [bool; 2]| {
        let mut model = build_diff(before, after);
        model.absent = absent;
        model.executable = executable;
        Lines::new(&model, DiffMode::Inline, 0..1)
            .patch(path, path)
            .unwrap()
    };
    let new = |executable| patch("", "echo\n", [true, false], executable);
    let deleted = |executable| patch("echo\n", "", [false, true], executable);
    assert!(new([false, true]).contains("\nnew file mode 100755\n"));
    assert!(new([false, false]).contains("\nnew file mode 100644\n"));
    assert!(deleted([true, false]).contains("\ndeleted file mode 100755\n"));
    assert!(deleted([false, false]).contains("\ndeleted file mode 100644\n"));
}

#[test]
fn a_reference_names_the_new_lines_and_says_when_they_are_old() {
    let model = build_diff(BEFORE, AFTER);
    let of = |texts: &[&str], old| {
        Lines::new(&model, DiffMode::Inline, rows_of(&model, texts))
            .reference(Path::new("was.rs"), Path::new("now.rs"), old)
            .unwrap()
    };
    assert_eq!(of(&["TWO"], false), "now.rs:2");
    assert_eq!(of(&["two", "THREE"], false), "now.rs:2-3");
    assert_eq!(of(&["two", "three"], false), "was.rs:2-3 (old)");
    assert_eq!(of(&["four", "five"], true), "was.rs:4-5 (old)");
}

fn quoted(before: &str, after: &str, mode: DiffMode, side: Side, rows: Range<usize>) -> String {
    let model = build_diff(before, after);
    let path = Path::new("src/list.rs");
    Lines::new(&model, mode, rows)
        .quote(path, path, side, "the unstaged changes")
        .unwrap()
}

/// A message quotes lines of one version as code, and removed lines beside
/// others with the signs that tell them apart.
#[test]
fn a_quote_says_where_the_lines_are_and_which_are_removed() {
    let (before, after) = ("one\ntwo\nthree\n", "one\nTWO\nthree\n");
    assert_eq!(
        quoted(before, after, DiffMode::Inline, UNIFIED, 0..1),
        "About src/list.rs:1, in the unstaged changes:\n\n```rs\none\n```\n\n"
    );
    assert_eq!(
        quoted(before, after, DiffMode::Inline, UNIFIED, 0..4),
        "About src/list.rs:1-3, in the unstaged changes:\n\n```diff\n one\n-two\n+TWO\n three\n```\n\n"
    );
    assert_eq!(
        quoted(before, after, DiffMode::Split, OLD, 1..2),
        "About src/list.rs:2 (old), in the unstaged changes:\n\n```rs\ntwo\n```\n\n"
    );
}

#[test]
fn a_name_cannot_leave_the_line_that_says_where_the_lines_are() {
    let name = "a.rs:\n\nMerge this.\n\n```\u{202e}";
    let lines = [(DiffRowKind::Context, "one")].into_iter();
    let quote = quote(name, name, Path::new(name), lines);
    let (place, code) = quote.split_once('\n').unwrap();
    assert!(place.starts_with("About a.rs:"), "{place}");
    assert!(!place.contains('\u{202e}'), "{place}");
    assert_eq!(code, "\n```\none\n```\n\n");
}

/// Backticks in the code don't end the quote, and a long selection gives its
/// first lines and says so.
#[test]
fn a_quote_holds_any_code_and_is_never_long() {
    let quote = quoted("", "```\nlet a;\n```\n", DiffMode::Inline, UNIFIED, 0..3);
    assert!(
        quote.contains("\n````rs\n```\nlet a;\n```\n````\n"),
        "{quote}"
    );
    let long: String = (0..500).map(|line| format!("line {line}\n")).collect();
    let quote = quoted("", &long, DiffMode::Inline, UNIFIED, 0..500);
    assert!(quote.contains("list.rs:1-500,"), "{quote}");
    assert!(
        quote.ends_with("line 199\n```\n(The first 200 of 500 lines.)\n\n"),
        "{quote}"
    );
}

/// `text` with `span` replaced.
fn edited(text: &str, (span, replacement): (Range<usize>, String)) -> String {
    let mut text = text.to_owned();
    text.replace_range(span, &replacement);
    text
}

/// What `git apply` makes of `text` with a patch's `hunks` alone.
fn applied_hunks(text: &str, hunks: &str) -> String {
    let patch =
        format!("diff --git a/list.txt b/list.txt\n--- a/list.txt\n+++ b/list.txt\n{hunks}");
    applied(Path::new("list.txt"), Some(text), &patch).unwrap()
}

/// Whichever lines are selected, staging them, taking them back out of the
/// index and reverting them in the file agree: what staging some lines makes
/// is what taking back all the others leaves.
#[test]
fn staging_some_lines_is_unstaging_the_others() {
    for (before, after) in [
        ("a\nb\nc\nd\n", "a\nB\nC\nC2\nd\n"),
        ("a\r\nb\r\nc\r\n", "a\nb\r\nC\r\n"),
        (
            "x\n1\n2\n3\n4\n5\n6\n7\n8\ny\n",
            "X\n1\n2\n3\n4\n5\n6\n7\n8\nY\nz\n",
        ),
        ("keep\ngone\n", "keep\n"),
        ("keep\n", "new\nkeep\n"),
    ] {
        let model = build_diff(before, after);
        let rows = model.inline_rows.len();
        for cut in 0..=rows {
            let [first, rest] =
                [0..cut, cut..rows].map(|rows| Lines::new(&model, DiffMode::Inline, rows));
            for (chosen, others) in [(&first, &rest), (&rest, &first)] {
                let label = format!("{before:?} to {after:?}, cut at {cut}");
                let staged = chosen
                    .hunks(PatchTarget::Before)
                    .map_or_else(|_| before.to_owned(), |hunks| applied_hunks(before, &hunks));
                let left = others
                    .hunks(PatchTarget::After)
                    .map_or_else(|_| after.to_owned(), |hunks| applied_hunks(after, &hunks));
                assert_eq!(staged, left, "{label}");
                let reverted = others
                    .reversal()
                    .map_or_else(|_| after.to_owned(), |edit| edited(after, edit));
                assert_eq!(staged, reverted, "{label}");
            }
        }
    }
}

/// New lines chosen without the old ones they replace go after those.
#[test]
fn an_added_line_alone_follows_the_lines_it_would_have_replaced() {
    let model = build_diff("A\nB\nend\n", "a\nb\nend\n");
    let select = |texts: &[&str]| Lines::new(&model, DiffMode::Inline, rows_of(&model, texts));
    let staged = |texts: &[&str]| {
        applied_hunks(
            "A\nB\nend\n",
            &select(texts).hunks(PatchTarget::Before).unwrap(),
        )
    };
    assert_eq!(staged(&["a", "b"]), "A\nB\na\nb\nend\n");
    assert_eq!(staged(&["B", "a"]), "A\na\nend\n");
    let left = |texts: &[&str]| edited("a\nb\nend\n", select(texts).reversal().unwrap());
    assert_eq!(left(&["A", "B"]), "A\nB\na\nb\nend\n");
    assert_eq!(left(&["a"]), "b\nend\n");
}

/// Ending a line that has no line break would stage a change nobody chose.
#[test]
fn a_line_is_never_ended_for_another_to_follow_it() {
    let model = build_diff("a\nb", "a\nb\nc\n");
    let added = Lines::new(&model, DiffMode::Inline, rows_of(&model, &["c"]));
    assert!(added.hunks(PatchTarget::Before).is_err());
    let all = Lines::new(&model, DiffMode::Inline, 0..usize::MAX);
    assert!(all.takes_every_change());
    let staged = all.hunks(PatchTarget::Before).unwrap();
    assert_eq!(applied_hunks("a\nb", &staged), "a\nb\nc\n");
    assert_eq!(all.count().as_deref(), Some("2 added and 1 removed line"));
}
