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
