use super::*;
use cagents::repository::editor_file::{FileFingerprint, LinkRefusal};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

fn read_request(worktree: &Path, path: &str, offset: u64) -> FileReadRequest {
    FileReadRequest {
        worktree: worktree.to_path_buf(),
        path: PathBuf::from(path),
        offset,
        expected: None,
    }
}

fn part(reply: FileReadReply) -> (PathBuf, FileFingerprint, u64, Vec<u8>) {
    match reply {
        FileReadReply::Part {
            source,
            fingerprint,
            total,
            bytes,
            ..
        } => (source, fingerprint, total, bytes),
        other => panic!("expected a part, got {other:?}"),
    }
}

fn write_request(worktree: &Path, path: &str, expected: SaveExpectation) -> FileWriteRequest {
    FileWriteRequest {
        worktree: worktree.to_path_buf(),
        path: PathBuf::from(path),
        expected,
        unless_read_only: false,
        content: "after\n".into(),
    }
}

fn hash(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

fn no_sync(_: &Root) -> std::io::Result<()> {
    Ok(())
}

#[test]
fn reads_a_file_in_parts_of_one_version() {
    let worktree = tempfile::tempdir().unwrap();
    let content: Vec<u8> = (0..FILE_PART_BYTES + 10).map(|byte| byte as u8).collect();
    std::fs::write(worktree.path().join("large.bin"), &content).unwrap();

    let (source, fingerprint, total, first) =
        part(read(&read_request(worktree.path(), "large.bin", 0)).unwrap());
    assert_eq!(source, PathBuf::from("large.bin"));
    assert_eq!(total, content.len() as u64);
    assert_eq!(first, content[..FILE_PART_BYTES]);

    let mut next = read_request(worktree.path(), "large.bin", first.len() as u64);
    next.expected = Some(fingerprint);
    let (_, same, _, rest) = part(read(&next).unwrap());
    assert_eq!(same, fingerprint);
    assert_eq!(rest, content[FILE_PART_BYTES..]);

    // Replaced between parts: the reader starts over rather than splicing
    // two versions together.
    std::fs::write(worktree.path().join("replacement"), b"new").unwrap();
    std::fs::rename(
        worktree.path().join("replacement"),
        worktree.path().join("large.bin"),
    )
    .unwrap();
    assert!(matches!(read(&next).unwrap(), FileReadReply::Changed));
}

#[test]
fn reads_through_links_only_inside_the_worktree() {
    let worktree = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(worktree.path().join("docs")).unwrap();
    std::fs::write(worktree.path().join("docs/guide.md"), "# Guide\n").unwrap();
    std::fs::write(outside.path().join("secret"), "private").unwrap();
    std::os::unix::fs::symlink("docs/guide.md", worktree.path().join("README.md")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret"),
        worktree.path().join("escape"),
    )
    .unwrap();

    let (source, _, _, bytes) = part(read(&read_request(worktree.path(), "README.md", 0)).unwrap());
    assert_eq!(source, PathBuf::from("docs/guide.md"));
    assert_eq!(bytes, b"# Guide\n");

    assert!(matches!(
        read(&read_request(worktree.path(), "escape", 0)).unwrap(),
        FileReadReply::Refused {
            refusal: LinkRefusal::LeavesWorktree,
            ..
        }
    ));
    assert!(matches!(
        read(&read_request(worktree.path(), "docs", 0)).unwrap(),
        FileReadReply::NotRegular { .. }
    ));
    assert!(read(&read_request(worktree.path(), "../escape", 0)).is_err());
    let missing = read(&read_request(worktree.path(), "gone.md", 0))
        .unwrap_err()
        .to_string();
    assert!(
        missing.contains("gone.md isn't in this checkout"),
        "{missing}"
    );
}

#[test]
fn saves_only_over_the_content_it_expects() {
    let worktree = tempfile::tempdir().unwrap();
    let file = worktree.path().join("notes.md");
    std::fs::write(&file, "before\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();

    let changed = write(
        &write_request(
            worktree.path(),
            "notes.md",
            SaveExpectation::OneOf(vec![hash(b"something else\n")]),
        ),
        None,
        no_sync,
    )
    .unwrap();
    assert_eq!(
        changed,
        FileWriteOutcome::Conflict {
            disk_hash: hash(b"before\n")
        }
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "before\n");

    let saved = write(
        &write_request(
            worktree.path(),
            "notes.md",
            SaveExpectation::OneOf(vec![hash(b"before\n")]),
        ),
        None,
        no_sync,
    )
    .unwrap();
    assert!(matches!(saved, FileWriteOutcome::Saved), "{saved:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "after\n");
    let metadata = std::fs::metadata(&file).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o640);
}

#[test]
fn a_version_that_arrives_as_the_save_lands_is_a_conflict_and_stays() {
    let worktree = tempfile::tempdir().unwrap();
    let file = worktree.path().join("notes.md");
    std::fs::write(&file, "before\n").unwrap();
    let other = file.clone();
    cagents::repository::editor_file::fixture_before_exchange(move || {
        std::fs::write(other, "newer\n").unwrap();
    });
    let refused = write(
        &write_request(
            worktree.path(),
            "notes.md",
            SaveExpectation::OneOf(vec![hash(b"before\n")]),
        ),
        None,
        no_sync,
    )
    .unwrap();
    assert_eq!(
        refused,
        FileWriteOutcome::Conflict {
            disk_hash: hash(b"newer\n")
        }
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "newer\n");
    assert_eq!(std::fs::read_dir(worktree.path()).unwrap().count(), 1);
}

#[test]
fn a_read_only_file_is_replaced_only_when_the_save_doesnt_ask() {
    let worktree = tempfile::tempdir().unwrap();
    let file = worktree.path().join("notes.md");
    std::fs::write(&file, "before\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
    assert!(matches!(
        read(&read_request(worktree.path(), "notes.md", 0)).unwrap(),
        FileReadReply::Part {
            read_only: true,
            ..
        }
    ));
    let mut request = write_request(worktree.path(), "notes.md", SaveExpectation::Any);
    request.unless_read_only = true;
    assert_eq!(
        write(&request, None, no_sync).unwrap(),
        FileWriteOutcome::ReadOnly
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "before\n");

    request.unless_read_only = false;
    assert_eq!(
        write(&request, None, no_sync).unwrap(),
        FileWriteOutcome::Saved
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "after\n");
    let metadata = std::fs::metadata(&file).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o444);
}

#[test]
fn overwrite_saves_whatever_is_there_and_reports_an_unconfirmed_sync() {
    let worktree = tempfile::tempdir().unwrap();
    std::fs::write(worktree.path().join("notes.md"), "changed elsewhere\n").unwrap();
    let saved = write(
        &write_request(worktree.path(), "notes.md", SaveExpectation::Any),
        None,
        |_| Err(std::io::Error::other("disk full")),
    )
    .unwrap();
    assert!(
        matches!(&saved, FileWriteOutcome::SavedUnconfirmed { error, .. } if error.contains("disk full")),
        "{saved:?}"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.path().join("notes.md")).unwrap(),
        "after\n"
    );
}

#[test]
fn refuses_to_save_through_a_link() {
    let worktree = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("config"), "private").unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("config"),
        worktree.path().join("notes.md"),
    )
    .unwrap();
    std::fs::write(worktree.path().join("real.md"), "before\n").unwrap();
    std::os::unix::fs::symlink("real.md", worktree.path().join("alias.md")).unwrap();

    for path in ["notes.md", "alias.md"] {
        let error = write(
            &write_request(worktree.path(), path, SaveExpectation::Any),
            None,
            no_sync,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("Reload it before saving"), "{error}");
    }
    assert_eq!(
        std::fs::read_to_string(outside.path().join("config")).unwrap(),
        "private"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.path().join("real.md")).unwrap(),
        "before\n"
    );
}

#[test]
fn neither_reads_nor_saves_outside_the_worktree() {
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("checkout");
    std::fs::create_dir(&worktree).unwrap();
    std::fs::write(parent.path().join("secret"), "private").unwrap();
    std::fs::create_dir(parent.path().join("elsewhere")).unwrap();
    std::fs::write(parent.path().join("elsewhere/notes.md"), "private").unwrap();
    std::os::unix::fs::symlink(parent.path().join("elsewhere"), worktree.join("linked")).unwrap();
    let absolute = parent.path().join("secret");
    let absolute = absolute.to_str().unwrap();

    for path in ["../secret", absolute, "linked/notes.md"] {
        assert!(
            !matches!(
                read(&read_request(&worktree, path, 0)),
                Ok(FileReadReply::Part { .. })
            ),
            "{path} was read"
        );
        assert!(
            write(
                &write_request(&worktree, path, SaveExpectation::Any),
                None,
                no_sync
            )
            .is_err(),
            "{path} was saved"
        );
    }
    assert_eq!(
        std::fs::read_to_string(parent.path().join("secret")).unwrap(),
        "private"
    );
    assert_eq!(
        std::fs::read_to_string(parent.path().join("elsewhere/notes.md")).unwrap(),
        "private"
    );
}
