//! What a waiting request may hold, and the whole of a change too large for it.
//!
//! A request is part of the conversation's state, which every window is sent
//! again as it changes, and a state past its limit ends the conversation. So
//! the requests that wait share a bound. A person asked to allow what was left
//! out has to be able to read it: a change goes to a private file on this
//! device, which the request names, for as long as the request waits.

use super::{ByteCounter, STATE_LIMIT};
use crate::chat::{ChangeKind, FileChange, Request, Subject, subject};
use std::{borrow::Cow, io::Write as _};

/// Outside `TMPDIR`, which is often backed by RAM.
const DIRECTORY: &str = "/var/tmp";
/// The most an editor pane opens; see [`crate::device_service`].
const MAX_BYTES: usize = crate::device_service::MAX_TEXT_BYTES as usize;

/// What the requests that wait may hold together, as the state counts it.
const WAITING: usize = STATE_LIMIT / 2;
/// What each may hold however many wait beside it: enough to say what it asks
/// and to name its files.
const LEAST: usize = 8 * 1024;
/// The same for a request without parts, such as a plan. It has nothing to
/// say that part of it is missing but its own text.
const LEAST_AS_TEXT: usize = 128 * 1024;

/// Said of a request that is cut short.
const TOO_LONG: &str = "This is too long to show in full here.";

/// Heads a file that isn't the exact patch, above its first header, where a
/// patch may say anything.
const SPELLED_OUT: &str =
    "Characters that would not show are written as their codes, such as \\u{202e}.";

/// The files written for requests that may still wait, removed with this.
#[derive(Default)]
pub(crate) struct ChangeFiles(Vec<(String, tempfile::TempPath)>);

impl ChangeFiles {
    /// Bounds what `request` carries. Patches that leaves out are written to a
    /// file the request then names, or said to be impossible to show, and a
    /// text it cuts says so. `pending` are the requests that wait beside it.
    pub(super) fn carry(&mut self, request: &mut Request, pending: &[Request]) {
        let beside: usize = pending
            .iter()
            .filter(|other| other.id != request.id)
            .map(counted)
            .sum();
        let least = if request.subject.is_some() {
            LEAST
        } else {
            LEAST_AS_TEXT
        };
        let room = WAITING.saturating_sub(beside).max(least);
        // The parts come first: the description repeats them as one text.
        let parts = room / 4 * 3;
        if let Some(subject) = &mut request.subject {
            let patches: usize = subject.changes.iter().map(|change| change.diff.len()).sum();
            if patches > subject::MAX_CARRIED_PATCH || counted(&**subject) > parts {
                self.shorten(&request.id, subject, pending, parts);
            }
        }
        let described = counted(&request.description);
        let left = room
            .saturating_sub(counted(&*request) - described)
            .max(room / 4);
        if described > left {
            cut(&mut request.description, left);
            // A surface reads the patch or the command from the first fence
            // to the last.
            if request.description.contains("```") {
                request.description.push_str("\n```");
            }
            // Ahead of everything, where no cut and no text can hide it.
            request.description.insert_str(0, "\n\n");
            request.description.insert_str(0, TOO_LONG);
        }
    }

    /// Leaves out of `subject` what `room` can't hold.
    fn shorten(&mut self, id: &str, subject: &mut Subject, pending: &[Request], room: usize) {
        // A patch the adapter itself couldn't keep is in no file either.
        let complete = subject.changes.iter().all(|change| !change.patch_too_large);
        let whole = complete.then(|| written(&subject.changes));
        let (mut left, mut patches) = (room, subject::MAX_CARRIED_PATCH);
        let mut omitted = false;
        for change in &mut subject.changes {
            if change.diff.is_empty() {
                continue;
            }
            match (
                left.checked_sub(counted(&change.diff)),
                patches.checked_sub(change.diff.len()),
            ) {
                (Some(rest), Some(fewer)) => (left, patches) = (rest, fewer),
                _ => {
                    change.diff = String::new();
                    change.patch_too_large = true;
                    omitted = true;
                }
            }
        }
        let mut short = false;
        for text in [&mut subject.literal, &mut subject.reason]
            .into_iter()
            .chain(&mut subject.notes)
            .chain(subject.details.iter_mut().map(|detail| &mut detail.value))
        {
            short |= cut(text, left);
            left = left.saturating_sub(counted(&*text));
        }
        if short {
            if !subject.unshown.is_empty() {
                subject.unshown.push(' ');
            }
            subject.unshown.push_str(TOO_LONG);
        }
        let Some(whole) = whole.filter(|whole| omitted && whole.len() <= MAX_BYTES) else {
            return;
        };
        // A person may still be reading a change they already answered, so
        // its file goes only once another needs one.
        self.0
            .retain(|(kept, _)| kept != id && pending.iter().any(|other| other.id == *kept));
        match save(&whole) {
            Ok(path) => {
                subject.whole = path.to_str().map(str::to_owned);
                self.0.push((id.to_owned(), path));
            }
            Err(error) => tracing::warn!(%error, "cannot save a large change for review"),
        }
    }
}

/// How much of the conversation's state `value` takes up.
fn counted<T: serde::Serialize>(value: &T) -> usize {
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// Cuts `text` to what [`counted`] puts within `room`, and says whether that
/// left anything out.
fn cut(text: &mut String, room: usize) -> bool {
    // The quotes around it.
    let mut used = 2;
    let end = text.char_indices().find_map(|(at, character)| {
        used += match character {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..' ' => 6,
            character => character.len_utf8(),
        };
        (used > room).then_some(at)
    });
    if let Some(end) = end {
        text.truncate(end);
    }
    end.is_some()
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
    use crate::chat::{LineOrigin, RequestKind};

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

    #[test]
    fn many_large_changes_wait_together_within_the_state_they_share() {
        let mut files = ChangeFiles::default();
        let mut waiting: Vec<Request> = Vec::new();
        for index in 0..12 {
            let mut request = asks(&format!("edit-{index}"), &[200 * 1024]);
            let patch = &request.subject.as_ref().unwrap().changes[0].diff;
            request.description = format!("/work/0.rs\n\n```diff\n{patch}```");
            files.carry(&mut request, &waiting);
            waiting.push(request);
        }
        let held: usize = waiting.iter().map(counted).sum();
        assert!(held <= STATE_LIMIT * 3 / 4, "{held}");
        assert!(waiting[0].shows_whole());
        assert!(waiting[0].description.starts_with("/work/0.rs"));
        for request in &waiting[1..] {
            let asked = request.subject.as_ref().unwrap();
            assert!(!asked.is_whole() && asked.opens_whole());
            assert_eq!(asked.changes[0].path, "/work/0.rs");
            let whole = std::fs::read_to_string(asked.whole.as_ref().unwrap()).unwrap();
            assert!(whole.contains(&"x".repeat(200 * 1024)));
            let text = &request.description;
            assert!(text.starts_with(&format!("{TOO_LONG}\n\n/work/0.rs\n\n```diff\n")));
            assert!(text.ends_with("\n```"));
        }
        // Once they are answered there is room again.
        let mut next = asks("next", &[200 * 1024]);
        files.carry(&mut next, &[]);
        assert!(next.shows_whole());
    }

    #[test]
    fn a_command_too_long_for_the_state_is_never_taken_for_all_of_it() {
        let mut files = ChangeFiles::default();
        let command = "echo \"\u{1}\"\n".repeat(STATE_LIMIT / 8);
        let mut request = asks("run", &[]);
        request.subject.as_mut().unwrap().literal = command.clone();
        request.description = format!("```sh\n{command}```");
        files.carry(&mut request, &[]);
        assert!(counted(&request) <= WAITING + LEAST);
        let asked = request.subject.as_ref().unwrap();
        assert!(!asked.literal.is_empty() && command.starts_with(&asked.literal));
        assert_eq!(asked.unshown, TOO_LONG);
        assert!(!request.shows_whole() && !asked.opens_whole());
        assert!(request.description.starts_with(TOO_LONG));
        assert!(files.0.is_empty());
    }

    #[test]
    fn a_plan_is_not_cut_for_what_waits_beside_it() {
        let mut files = ChangeFiles::default();
        let mut edit = asks("edit", &[250 * 1024]);
        edit.description = "x".repeat(200 * 1024);
        files.carry(&mut edit, &[]);
        let mut plan = asks("plan", &[]);
        plan.kind = RequestKind::Plan;
        plan.subject = None;
        plan.description = "Do one thing, then the next.\n".repeat(4 * 1024);
        let before = plan.clone();
        files.carry(&mut plan, &[edit]);
        assert_eq!(plan, before);
    }

    #[test]
    fn a_text_is_cut_to_what_the_state_counts() {
        for text in ["plain", "\"\\\n\r\t\u{8}\u{c}", "\0\u{1f}\u{7f}", "é漢🙂"] {
            for room in 2..=counted(&text) {
                let mut short = text.to_owned();
                assert_eq!(cut(&mut short, room), room < counted(&text));
                assert!(counted(&short) <= room);
                assert!(text.starts_with(&short));
            }
        }
    }
}
