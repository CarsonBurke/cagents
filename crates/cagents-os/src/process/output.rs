//! What a process printed, made fit for a person to read.

use crate::credentials::without_credentials;

/// The most characters of one printed line that are shown.
const LINE_LIMIT: usize = 1000;
/// The most lines shown, and how many of them come from the start. A hook
/// names what it is running first and why it failed last.
const LINES: usize = 300;
const FIRST_LINES: usize = 60;

/// The lines of `bytes` that say something, without escape sequences,
/// progress a later update overwrote, or credentials, each bounded.
pub fn readable(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    bytes
        .split(|byte| *byte == b'\n')
        .map(|line| {
            let line = without_escapes(&String::from_utf8_lossy(line));
            // A carriage return starts the line again.
            let line = line
                .rsplit('\r')
                .find(|part| !part.trim().is_empty())
                .unwrap_or_default();
            // Redacted before it is cut, so a cut can't hide what marks a
            // credential as one.
            bounded(without_credentials(line.trim_end()), LINE_LIMIT)
        })
        // Git leads what a server says with `remote:`, its blank lines too.
        .filter(|line| !matches!(line.trim(), "" | "remote:"))
}

/// `bytes` as printed, except that a line quoting a credential is as
/// [`readable`] shows it, however long. Each line keeps its place and its end.
/// `cut` says that the last one may be missing its end.
pub(super) fn quoting_no_credential(bytes: &[u8], cut: bool) -> Vec<u8> {
    let mut quoted = Vec::with_capacity(bytes.len());
    for printed in bytes.split_inclusive(|byte| matches!(byte, b'\n' | b'\r')) {
        let ended = printed.ends_with(b"\n") || printed.ends_with(b"\r");
        let (line, end) = printed.split_at(printed.len() - usize::from(ended));
        let cut = cut && !ended;
        let text = String::from_utf8_lossy(line);
        let plain = without_escapes(&text);
        let shown = hiding_credentials(&plain, cut);
        // An escape sequence, which isn't shown, can hold a link's address.
        if shown == plain && hiding_credentials(&text, cut) == text {
            quoted.extend_from_slice(line);
        } else {
            quoted.extend_from_slice(shown.as_bytes());
        }
        quoted.extend_from_slice(end);
    }
    quoted
}

/// [`without_credentials`], which knows a cut line by the mark at its end,
/// for one that may be `cut` without a mark.
fn hiding_credentials(line: &str, cut: bool) -> String {
    if !cut {
        return without_credentials(line);
    }
    let shown = without_credentials(&format!("{line}\u{2026}"));
    match shown.strip_suffix('\u{2026}') {
        Some(line) => line.to_owned(),
        None => shown,
    }
}

/// Whether Git printed `line` to say what it is doing, rather than why it
/// stopped.
pub(super) fn is_git_progress(line: &str) -> bool {
    [
        "Preparing worktree (",
        "Cloning into ",
        "Updating files:",
        "HEAD is now at ",
        "Switched to ",
        "From ",
        "To ",
    ]
    .iter()
    .any(|start| line.starts_with(start))
}

/// Whether `line` has no words, such as the frame a server draws around a
/// message.
pub(super) fn is_decoration(line: &str) -> bool {
    !line
        .strip_prefix("remote:")
        .unwrap_or(line)
        .contains(char::is_alphanumeric)
}

/// What Git closes with when the program it reached a remote through failed,
/// after what that program printed.
pub(super) const UNREADABLE_REMOTE: &str = "fatal: Could not read from remote repository.";

/// Whether Git printed `line` to close with after the reason it gave, or that
/// the program it ran gave: that it failed, or advice for a terminal.
pub(super) fn is_git_epilogue(line: &str) -> bool {
    [
        UNREADABLE_REMOTE,
        "Please make sure you have the correct access rights",
        "and the repository exists.",
        "error: failed to push some refs to ",
        // What `git submodule foreach` says of the command it ran.
        "fatal: run_command returned non-zero status",
        "hint:",
    ]
    .iter()
    .any(|start| line.starts_with(start))
}

pub(super) fn bounded(line: String, limit: usize) -> String {
    match line.char_indices().nth(limit) {
        Some((index, _)) => format!("{}\u{2026}", &line[..index]),
        None => line,
    }
}

/// Replaces the middle of a long output with a count of what is left out.
pub(super) fn shorten(lines: &mut Vec<String>) {
    let Some(omitted) = lines
        .len()
        .checked_sub(LINES)
        .filter(|omitted| *omitted > 0)
    else {
        return;
    };
    lines.splice(
        FIRST_LINES..FIRST_LINES + omitted,
        [format!("[{omitted} lines not shown]")],
    );
}

/// `line` without terminal control sequences, its tabs as spaces.
pub fn without_escapes(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut characters = line.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\u{1b}' => match characters.next() {
                // Parameters, then one final byte.
                Some('[') => {
                    characters.find(|character| ('\u{40}'..='\u{7e}').contains(character));
                }
                // A string, such as a link's address, to BEL or `ESC \`.
                Some(']') => {
                    while let Some(character) = characters.next() {
                        if character == '\u{7}' {
                            break;
                        }
                        if character == '\u{1b}' {
                            characters.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                // A character set's name follows.
                Some('(' | ')') => {
                    characters.next();
                }
                _ => {}
            },
            '\t' => out.push_str("    "),
            '\r' => out.push(character),
            character if character.is_control() => {}
            character => out.push(character),
        }
    }
    out
}

/// A stream's first and last bytes, in whole lines, for output that is kept
/// only in case the command fails.
pub(super) struct Ends {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    /// How much each end may hold.
    half: usize,
    dropped: bool,
}

/// Stands for the bytes [`Ends`] dropped, on a line of its own.
pub const DROPPED: &[u8] = b"[some output not kept]\n";

impl Ends {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: std::collections::VecDeque::new(),
            half: limit.saturating_sub(DROPPED.len()) / 2,
            dropped: false,
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) {
        let (head, tail) = bytes.split_at(bytes.len().min(self.half - self.head.len()));
        self.head.extend_from_slice(head);
        self.tail.extend(tail);
        let excess = self.tail.len().saturating_sub(self.half);
        self.dropped |= excess > 0;
        self.tail.drain(..excess);
    }

    /// Where bytes were dropped, the lines they cut are too: half an address
    /// would hide that the rest of it is a password.
    pub(super) fn into_bytes(self) -> Vec<u8> {
        let Self {
            mut head,
            tail,
            dropped,
            ..
        } = self;
        let mut tail = tail.into_iter();
        if dropped {
            let whole = head.iter().rposition(|byte| *byte == b'\n');
            head.truncate(whole.map_or(0, |end| end + 1));
            head.extend_from_slice(DROPPED);
            tail.find(|byte| *byte == b'\n');
        }
        head.extend(tail);
        head
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn output_is_read_without_escapes_progress_or_credentials() {
        let printed = b"\x1b[31mlint\x1b[0m:\tsrc/main.rs\n\nWriting: 10%\rWriting: 100%\r\n\
            remote: \n\x1b]8;;https://x.invalid\x1b\\link\x1b]8;;\x07\n\
            fatal: unable to access 'https://me:pa\x1b[0mss@example.invalid/a.git/'\n";
        assert_eq!(
            readable(printed).collect::<Vec<_>>(),
            [
                "lint:    src/main.rs",
                "Writing: 100%",
                "link",
                "fatal: unable to access 'https://[redacted]@example.invalid/a.git/'",
            ]
        );
    }

    #[test]
    fn only_a_line_that_quotes_a_credential_is_changed() {
        let kept = |bytes: &[u8]| {
            assert_eq!(
                quoting_no_credential(bytes, false),
                bytes,
                "{}",
                String::from_utf8_lossy(bytes)
            );
        };
        kept(b"");
        kept(b"\x1b[31mlint\x1b[0m:\tsrc/main.rs\r\n\nWriting: 10%\rWriting: 100%\r\nno end");
        kept(b"not text: \xff\xfe\nhttps://example.invalid");
        for (printed, shown) in [
            (
                &b"a\xff\n\nx \xff https://me:pa\xffss@example.invalid/\r\nz\xff"[..],
                "a\u{fffd}\n\nx \u{fffd} https://[redacted]@example.invalid/\r\nz\u{fffd}",
            ),
            (
                &b"https://me:pa\x1b[0mss@example.invalid/a.git\n"[..],
                "https://[redacted]@example.invalid/a.git\n",
            ),
            (
                &b"\x1b]8;;https://me:pass@example.invalid\x1b\\link\x1b]8;;\x07\n"[..],
                "link\n",
            ),
            (
                &b"Authorization: opaque\rWriting: 100%\n"[..],
                "Authorization: [redacted]\rWriting: 100%\n",
            ),
        ] {
            let quoted = quoting_no_credential(printed, false);
            assert_eq!(String::from_utf8_lossy(&quoted), shown);
            assert_eq!(quoting_no_credential(&quoted, false), quoted);
        }
        // Output that stopped anywhere may end within an address.
        for (printed, shown) in [
            ("one\nto https://me:pas", "one\nto https://[redacted]"),
            (
                "one\nto https://example.invalid/a",
                "one\nto https://example.invalid/a",
            ),
            (
                "to https://example.invalid\n",
                "to https://example.invalid\n",
            ),
        ] {
            let quoted = quoting_no_credential(printed.as_bytes(), true);
            assert_eq!(String::from_utf8(quoted).unwrap(), shown);
        }
    }

    #[test]
    fn long_output_keeps_its_start_and_its_end() {
        let mut lines: Vec<String> = (0..1000).map(|line| line.to_string()).collect();
        shorten(&mut lines);
        assert_eq!(lines.len(), LINES + 1);
        assert_eq!(lines[0], "0");
        assert_eq!(lines[FIRST_LINES], "[700 lines not shown]");
        assert_eq!(lines[FIRST_LINES + 1], "760");
        assert_eq!(lines.last().unwrap(), "999");
    }

    #[test]
    fn a_cut_never_leaves_part_of_a_line() {
        let mut ends = Ends::new(80);
        ends.push(b"first line\nhttps://user:");
        ends.push(&b"x".repeat(500));
        ends.push(b"secret@example.invalid\nlast line\n");
        assert_eq!(
            String::from_utf8(ends.into_bytes()).unwrap(),
            "first line\n[some output not kept]\nlast line\n"
        );
        let mut short = Ends::new(64);
        short.push(b"all of it, with no line end");
        assert_eq!(short.into_bytes(), b"all of it, with no line end");
    }
}
