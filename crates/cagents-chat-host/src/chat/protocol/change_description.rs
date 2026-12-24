//! A file change approval as one text.

use crate::chat::{self, ChangeKind, FileChange, subject::Undrawn};

/// What asking to write a whole file leaves open: an agent calls the file new
/// without saying whether there is one at its path already.
pub(super) fn may_replace(changes: &[FileChange]) -> Option<&'static str> {
    changes
        .iter()
        .any(|change| change.kind == ChangeKind::Added)
        .then_some(match changes {
            [_] => "If the file already exists, this replaces all of it.",
            _ => "A new file here replaces any file already at its path.",
        })
}

pub(super) const LINE_BREAKS_UNSEEN: &str =
    "This also changes line breaks, which the patch doesn\u{2019}t show.";

/// Whether making `before` into `after` changes how lines end. A patch is made
/// of lines, so it doesn't show that; see [`LINE_BREAKS_UNSEEN`].
pub(super) fn unseen_line_breaks(before: &str, after: &str) -> bool {
    let unix = |text: &str| {
        text.match_indices('\n')
            .any(|(at, _)| !text[..at].ends_with('\r'))
    };
    !before.is_empty()
        && !after.is_empty()
        && (before.ends_with('\n') != after.ends_with('\n')
            || before.contains('\r') != after.contains('\r')
            || (before.contains('\n') && after.contains('\n') && unix(before) != unix(after)))
}

/// What a file change approval asks, in the shape every surface reads a
/// patch from: why, the root it asks to write under and the files, then the
/// patch as one fenced block. In the block a file is named above its hunks
/// wherever they don't say which file they are for or what becomes of it.
pub(super) fn file_change_description(
    reason: &str,
    root: Option<&str>,
    changes: &[FileChange],
) -> String {
    let mut carried = changes.to_vec();
    chat::subject::bound(&mut carried);
    let changes = carried.as_slice();
    // The block runs from the first fence, which neither the reason, the
    // model's own text, nor a file's name may open.
    let unfenced = |text: &str| text.replace("```", "'''");
    // A name is one line, whatever characters are in it.
    let name = |path: &str| unfenced(path).replace(char::is_control, "\u{fffd}");
    let reason = unfenced(reason.trim());
    let mut said: Vec<String> = Vec::new();
    if !reason.is_empty() {
        said.push(reason);
    }
    if let Some(root) = root {
        said.push(format!("Asks to write in: {}", name(root)));
    }
    said.extend(changes.iter().map(|change| name(&change.path)));
    let mut patch = String::new();
    for change in changes {
        let path = name(&change.path);
        let undrawn = change.undrawn();
        let becomes = match &change.kind {
            ChangeKind::Added => Some(format!("{path} (new file)")),
            ChangeKind::Deleted => Some(format!("{path} (deleted)")),
            ChangeKind::Renamed { from } => Some(format!("{} \u{2192} {path}", name(from))),
            ChangeKind::Updated => (changes.len() > 1 || undrawn.is_some()).then_some(path),
        };
        if let Some(heading) = becomes {
            patch.push_str(&heading);
            patch.push_str(match undrawn {
                Some(Undrawn::TooLarge) => ": its patch is too large to show here",
                Some(Undrawn::NothingToShow) => ": its change can\u{2019}t be shown as lines",
                None => "",
            });
            patch.push('\n');
        }
        patch.push_str(change.diff.trim_end_matches('\n'));
        if !change.diff.is_empty() {
            patch.push('\n');
        }
    }
    let said = said.join("\n");
    if patch.is_empty() {
        return said;
    }
    format!("{said}\n\n```diff\n{patch}```")
}
