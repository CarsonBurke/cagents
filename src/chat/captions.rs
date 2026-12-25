//! How a message names, beneath or after its words, the pictures and files
//! sent with it: the `[Image N]` labels cagents gives stored images, and the
//! lines by which a provider without file input is told their paths.

use super::quotation::{ATTACHED_FILE, IMAGE_LIST};

const UNLABELED_IMAGE: &str = "Unlabeled image";

/// Whether `text` does nothing but name pictures and files. Whatever else
/// stands in it, someone wrote.
pub fn names_files(text: &str) -> bool {
    let mut listed = false;
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .all(|line| {
            if line == IMAGE_LIST.trim_start() {
                listed = true;
                return true;
            }
            let (labels, rest) = after_labels(line);
            if let Some(path) = rest.strip_prefix(ATTACHED_FILE) {
                return serde_json::from_str::<String>(path)
                    .is_ok_and(|path| path.starts_with('/'));
            }
            let path = |rest: &str| rest.is_empty() || rest.starts_with(": /");
            match rest.strip_prefix(UNLABELED_IMAGE) {
                Some(rest) => listed && !labels && path(rest),
                None => labels && (rest.is_empty() || listed && path(rest)),
            }
        })
}

/// `line` without the labels it ends with.
pub fn without_labels(line: &str) -> &str {
    let mut line = line.trim_end();
    while let Some((before, label)) = line.rsplit_once("[Image ")
        && label.strip_suffix(']').is_some_and(is_number)
    {
        line = before.trim_end();
    }
    line
}

/// What follows the labels `line` opens with, and whether it has any.
fn after_labels(line: &str) -> (bool, &str) {
    let mut rest = line;
    while let Some((number, after)) = rest
        .strip_prefix("[Image ")
        .and_then(|label| label.split_once(']'))
        && is_number(number)
    {
        rest = after.trim_start();
    }
    (rest.len() < line.len(), rest)
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn only_the_names_of_files_are_no_words() {
        for names in [
            "",
            "\n[Image 7]",
            " [Image 7] [Image 8]",
            "\nAttached file (read this exact path): \"/tmp/a \\\"b\\\".txt\"",
            "[Image 7] Attached file (read this exact path): \"/tmp/shot.png\"",
            "\nImage inputs (in order):\n[Image 7]: /tmp/shot.png\nUnlabeled image\nUnlabeled image: /tmp/a.png",
        ] {
            assert!(names_files(names), "{names:?}");
        }
        for words in [
            "but only to the test branch",
            "[log.txt]",
            "[Image 7] but only this one",
            "[Image 7]\nbut only this one",
            "[Image 7]: /tmp/shot.png",
            "[Image 7]: not this one",
            "Unlabeled image",
            "Image inputs (in order):\nUnlabeled image, don't push",
            "Attached file (read this exact path): see above",
        ] {
            assert!(!names_files(words), "{words:?}");
        }
    }

    #[test]
    fn labels_are_told_from_the_words_before_them() {
        assert_eq!(without_labels("Fix this [Image 7] [Image 8]"), "Fix this");
        assert_eq!(without_labels("Fix [Image 7] now"), "Fix [Image 7] now");
        assert_eq!(without_labels("Fix [Image x]"), "Fix [Image x]");
    }
}
