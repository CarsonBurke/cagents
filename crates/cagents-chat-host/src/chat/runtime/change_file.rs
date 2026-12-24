//! The whole of a change too large for its request to carry.
//!
//! A request is part of the conversation's state, which every window is sent
//! again as it changes, so its patches are bounded. A person asked to allow
//! what was left out has to be able to read it: it goes to a private file on
//! this device, which the request names, for as long as the request waits.

use crate::chat::{ChangeKind, FileChange, Request, subject};
use std::{borrow::Cow, io::Write as _};

/// Outside `TMPDIR`, which is often backed by RAM.
const DIRECTORY: &str = "/var/tmp";
/// The most an editor pane opens; see [`crate::device_service`].
const MAX_BYTES: usize = crate::device_service::MAX_TEXT_BYTES as usize;

/// Heads a file that isn't the exact patch, above its first header, where a
/// patch may say anything.
const SPELLED_OUT: &str =
    "Characters that would not show are written as their codes, such as \\u{202e}.";

/// The files written for requests that may still wait, removed with this.
#[derive(Default)]
pub(crate) struct ChangeFiles(Vec<(String, tempfile::TempPath)>);

impl ChangeFiles {
    /// Bounds the patches `request` carries. What that leaves out is written
    /// to a file the request then names, or said to be impossible to show.
    /// `pending` are the requests that wait beside it.
    pub(super) fn carry(&mut self, request: &mut Request, pending: &[Request]) {
        let Some(subject) = &mut request.subject else {
            return;
        };
        let carried: usize = subject.changes.iter().map(|change| change.diff.len()).sum();
        if carried <= subject::MAX_CARRIED_PATCH {
            return;
        }
        // A patch the adapter itself couldn't keep is in no file either.
        let complete = subject.changes.iter().all(|change| !change.patch_too_large);
        let whole = complete.then(|| written(&subject.changes));
        subject::bound(&mut subject.changes);
        let Some(whole) = whole.filter(|whole| whole.len() <= MAX_BYTES) else {
            return;
        };
        // A person may still be reading a change they already answered, so
        // its file goes only once another needs one.
        self.0
            .retain(|(id, _)| *id != request.id && pending.iter().any(|other| other.id == *id));
        match save(&whole) {
            Ok(path) => {
                subject.whole = path.to_str().map(str::to_owned);
                self.0.push((request.id.clone(), path));
            }
            Err(error) => tracing::warn!(%error, "cannot save a large change for review"),
        }
    }
}

/// Every change as one patch, each file under its own header.
fn written(changes: &[FileChange]) -> String {
    let mut whole = String::new();
    for change in changes {
        // A name is one line, whatever characters are in it.
        let name = |path: &str| path.replace(char::is_control, "\u{fffd}");
        let path = name(&change.path);
        let (before, after) = match &change.kind {
            ChangeKind::Added => ("/dev/null".to_owned(), path),
            ChangeKind::Deleted => (path, "/dev/null".to_owned()),
            ChangeKind::Updated => (path.clone(), path),
            ChangeKind::Renamed { from } => (name(from), path),
        };
        whole.push_str(&format!("--- {before}\n+++ {after}\n"));
        whole.push_str(change.diff.trim_end_matches('\n'));
        whole.push_str("\n\n");
    }
    // A person allows what they read here, so nothing in it may hide.
    match subject::spelled_out(&whole) {
        Cow::Borrowed(_) => whole,
        Cow::Owned(shown) => format!("{SPELLED_OUT}\n\n{shown}"),
    }
}

/// A file only this user can read, and nobody writes to again.
fn save(whole: &str) -> std::io::Result<tempfile::TempPath> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut file = tempfile::Builder::new()
        .prefix("cagents-change-")
        .suffix(".diff")
        .tempfile_in(DIRECTORY)?;
    file.write_all(whole.as_bytes())?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o400))?;
    Ok(file.into_temp_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{LineOrigin, RequestKind, Subject};

    fn asks(id: &str, sizes: &[usize]) -> Request {
        let changes = sizes
            .iter()
            .enumerate()
            .map(|(index, size)| FileChange {
                path: format!("/work/{index}.rs"),
                kind: ChangeKind::Updated,
                diff: format!("@@ -1 +1 @@\n-{index}\n+{}\n", "x".repeat(*size)),
                lines: LineOrigin::File,
                patch_too_large: false,
            })
            .collect();
        Request {
            kind: RequestKind::Approval,
            id: id.into(),
            title: "File change approval".into(),
            description: String::new(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: Some(Box::new(Subject {
                changes,
                ..Subject::default()
            })),
        }
    }

    #[test]
    fn a_change_a_request_can_carry_is_left_as_it_is() {
        let mut files = ChangeFiles::default();
        let mut request = asks("small", &[10, 20]);
        let before = request.clone();
        files.carry(&mut request, &[]);
        assert_eq!(request, before);
        assert!(files.0.is_empty());
    }

    #[test]
    fn what_a_request_cannot_carry_is_whole_in_a_private_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let mut files = ChangeFiles::default();
        let mut request = asks("large", &[10, subject::MAX_CARRIED_PATCH]);
        files.carry(&mut request, &[]);
        let asked = request.subject.as_ref().unwrap();
        assert!(!asked.is_whole());
        assert!(asked.opens_whole());
        assert!(!asked.changes[0].patch_too_large);
        assert!(asked.changes[1].patch_too_large);
        let path = std::path::PathBuf::from(asked.whole.as_ref().unwrap());
        let whole = std::fs::read_to_string(&path).unwrap();
        assert!(whole.contains("--- /work/0.rs\n+++ /work/0.rs\n@@ -1 +1 @@\n-0\n"));
        assert!(whole.contains(&"x".repeat(subject::MAX_CARRIED_PATCH)));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o400);
        // It stays while its request waits, and goes for the next one after.
        let mut next = asks("next", &[subject::MAX_CARRIED_PATCH]);
        files.carry(&mut next, std::slice::from_ref(&request));
        assert!(path.exists());
        files.carry(&mut asks("last", &[subject::MAX_CARRIED_PATCH]), &[next]);
        assert!(!path.exists());
        drop(files);
        assert!(!std::path::Path::new(asked.whole.as_ref().unwrap()).exists());
    }

    #[test]
    fn nothing_hides_in_the_file_a_large_change_is_read_from() {
        let mut files = ChangeFiles::default();
        let mut request = asks("hidden", &[subject::MAX_CARRIED_PATCH]);
        let change = &mut request.subject.as_mut().unwrap().changes[0];
        change.path = "/work/\u{202e}txt.sh".into();
        change.diff.push_str("+rm \u{202e}cod.a\n");
        files.carry(&mut request, &[]);
        let path = request.subject.unwrap().whole.unwrap();
        let whole = std::fs::read_to_string(path).unwrap();
        assert!(!whole.contains('\u{202e}'));
        assert!(whole.starts_with(SPELLED_OUT));
        assert!(whole.contains("\n+++ /work/\\u{202e}txt.sh\n"));
        assert!(whole.contains("\n+rm \\u{202e}cod.a\n"));
    }

    #[test]
    fn a_change_that_fits_nowhere_names_no_file() {
        let mut files = ChangeFiles::default();
        let mut request = asks("huge", &[MAX_BYTES]);
        files.carry(&mut request, &[]);
        let asked = request.subject.as_ref().unwrap();
        assert!(!asked.is_whole() && !asked.opens_whole());
        // Nor does one the adapter had already left a patch out of.
        let mut request = asks("partial", &[10, subject::MAX_CARRIED_PATCH]);
        request.subject.as_mut().unwrap().changes[0].patch_too_large = true;
        files.carry(&mut request, &[]);
        assert!(!request.subject.as_ref().unwrap().opens_whole());
        assert!(files.0.is_empty());
    }
}
