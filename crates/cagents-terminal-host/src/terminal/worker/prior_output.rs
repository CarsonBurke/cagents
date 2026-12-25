//! What a terminal that starts in place of another shows first: the end of
//! what the other printed, as after the computer restarted.

use super::{
    transcript::{end_of, last_size, opening_size},
    *,
};

/// More than a transcript holds.
const READ: u64 = 4 << 20;
/// How much of the end is drawn again, and what that may come to.
const DRAWN: usize = 256 << 10;
const MARKER: &[u8] =
    b"\x1b[0m\r\n\x1b[2mThe output above is from before this terminal started again.\x1b[0m\r\n";

pub(super) struct PriorOutput {
    /// Draws it on a new terminal, and ends on a line of its own.
    pub(super) drawn: Vec<u8>,
    /// The transcript of the terminal that starts lacks it.
    pub(super) unrecorded: bool,
}

impl PriorOutput {
    /// `None` when there is none, or for a provider's own console, which
    /// shows its conversation again by itself.
    pub(super) fn read(session: &TerminalSession, options: TerminalOptions) -> Option<Self> {
        if crate::agent::Provider::launched(&session.launch).is_some() {
            return None;
        }
        let own = session.transcript_path.as_deref()?;
        let (output, unrecorded) = match printed(own) {
            Some(output) => (output, false),
            None => {
                let other = own.with_file_name(format!("{}.log", session.predecessor?));
                (printed(&other)?, true)
            }
        };
        match draw(&output, options) {
            Ok(drawn) => drawn.map(|drawn| Self { drawn, unrecorded }),
            Err(error) => {
                tracing::warn!(%error, terminal = %session.id, "could not draw earlier terminal output");
                None
            }
        }
    }
}

/// The folder the shell of `session`, or of the terminal it takes the place
/// of, was in last, as far as it said so and it can still be entered. `None`
/// for a command or an agent, which runs again where it ran.
pub(super) fn last_directory(session: &TerminalSession) -> Option<PathBuf> {
    if !session.launch.is_interactive_shell() {
        return None;
    }
    let own = session.transcript_path.as_deref()?;
    let other = session
        .predecessor
        .map(|other| own.with_file_name(format!("{other}.log")));
    std::iter::once(own.to_path_buf())
        .chain(other)
        .find_map(|path| reported_directory(&recorded(&path).ok()?.1))
        // Looking inside takes the permission that entering it does.
        .filter(|directory| directory.join(".").is_dir())
}

/// The last folder on this computer that `printed` says the shell went to.
fn reported_directory(printed: &[u8]) -> Option<PathBuf> {
    printed
        .split(|&byte| byte == b'\x1b')
        .rev()
        .filter_map(|sequence| sequence.strip_prefix(b"]7;"))
        .find_map(|report| {
            let report = report.split(|&byte| byte == b'\x07').next()?;
            working_directory_path(
                std::str::from_utf8(report).ok()?,
                crate::file_url::host_name,
            )
        })
}

/// The end of the transcript at `path`, and whether that lacks its start.
pub(super) fn recorded(path: &std::path::Path) -> std::io::Result<(bool, Vec<u8>)> {
    last_recorded(path, READ)
}

/// The last `most` bytes of the transcript at `path`, and whether they lack
/// its start.
pub(super) fn last_recorded(path: &std::path::Path, most: u64) -> std::io::Result<(bool, Vec<u8>)> {
    if let Some(staged) = super::transcript::staged_compaction_path(path) {
        match end_of_file(&staged, most) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(%error, "could not read compacted terminal output");
            }
            Err(_) => {}
            recorded => return recorded,
        }
    }
    end_of_file(path, most)
}

fn end_of_file(path: &std::path::Path, most: u64) -> std::io::Result<(bool, Vec<u8>)> {
    let file = crate::secure_file::open_existing_private_file_readonly(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(most);
    let mut end = vec![0; (length - start) as usize];
    file.read_exact_at(&mut end, start)?;
    Ok((start > 0, end))
}

/// The end of what the transcript at `path` says was printed on the primary
/// screen; `None` if that is nothing.
fn printed(path: &std::path::Path) -> Option<Vec<u8>> {
    match recorded(path) {
        Ok((cut, printed)) => {
            let cut = cut || printed.starts_with(TRANSCRIPT_TRUNCATED_MARKER);
            let end = end_of(&on_primary_screen(&printed, cut), DRAWN);
            let mut rest = end.as_slice();
            while let Some((0, length, _)) = next_size(rest) {
                rest = &rest[length..];
            }
            (!rest.is_empty()).then_some(end)
        }
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "could not read earlier terminal output");
            }
            None
        }
    }
}

/// `printed` as lines above a new terminal's first, none of whose modes,
/// titles or requests reach that terminal.
fn draw(printed: &[u8], options: TerminalOptions) -> Result<Option<Vec<u8>>, String> {
    let failed = |error: ghostty_vt::Error| error.to_string();
    let (columns, rows) = (options.cols, options.rows);
    let mut screen = Terminal::new(options).map_err(failed)?;
    let mut rest = printed;
    while let Some((at, length, (columns, rows))) = next_size(rest) {
        screen.vt_write(&rest[..at]);
        screen.resize(columns, rows, 1, 1).map_err(failed)?;
        rest = &rest[at + length..];
    }
    screen.vt_write(rest);
    // Back to a plain primary screen, whatever was running, at the new
    // terminal's width, past which nothing in a row can be drawn, and with all
    // of it scrolled out.
    screen.vt_write(b"\x18\x1b[?47l\x1b[?6l\x1b[?69l\x1b[r\x1b[0m\x1b]8;;\x1b\\");
    screen.resize(columns, rows, 1, 1).map_err(failed)?;
    screen.vt_write(format!("\x1b[{rows};1H").as_bytes());
    screen.vt_write(&b"\r\n".repeat(usize::from(rows)));
    let mut drawn = carry::scrolled_out(&screen, DRAWN)?;
    while let Some(end) = [b"\r\n".as_slice(), b"\x1b[0m"]
        .into_iter()
        .find_map(|blank| drawn.strip_suffix(blank))
        .map(<[u8]>::len)
    {
        drawn.truncate(end);
    }
    if drawn.is_empty() {
        return Ok(None);
    }
    drawn.extend_from_slice(MARKER);
    Ok(Some(drawn))
}

/// Where `printed` next names a size, how long that is, and the size.
fn next_size(printed: &[u8]) -> Option<(usize, usize, (u16, u16))> {
    let mut bytes = printed.iter().enumerate();
    bytes.find_map(|(at, _)| {
        let (length, size) = opening_size(&printed[at..])?;
        Some((at, length, size))
    })
}

/// `printed` without what programs drew on the alternate screen, which is a
/// screen of its own. `cut` is whether it lacks its start, which such a program
/// may have drawn.
fn on_primary_screen(printed: &[u8], cut: bool) -> Vec<u8> {
    let mut kept = Vec::new();
    let (mut from, mut at) = (0, 0);
    let mut alternate = false;
    let mut switched = false;
    while let Some(escape) = printed[at..].iter().position(|&byte| byte == b'\x1b') {
        at += escape;
        let rest = &printed[at..];
        if let Some((length, _)) = opening_size(rest) {
            if alternate {
                kept.extend_from_slice(&rest[..length]);
            }
            at += length;
        } else if let Some((length, enters)) = screen_switch(rest) {
            if !enters && !alternate && !switched && cut {
                kept.extend_from_slice(last_size(&printed[..at]));
            } else if !alternate {
                kept.extend_from_slice(&printed[from..at]);
            }
            from = at + length;
            alternate = enters;
            switched = true;
            at += length;
        } else {
            at += 1;
        }
    }
    if !alternate {
        kept.extend_from_slice(&printed[from..]);
    }
    kept
}

/// How long the switch to or from the alternate screen is that `printed` opens
/// with, and whether it enters it.
fn screen_switch(printed: &[u8]) -> Option<(usize, bool)> {
    const SWITCHES: [&[u8]; 3] = [b"\x1b[?1049", b"\x1b[?1047", b"\x1b[?47"];
    let switch = SWITCHES
        .into_iter()
        .find(|switch| printed.starts_with(switch))?;
    match printed.get(switch.len())? {
        b'h' => Some((switch.len() + 1, true)),
        b'l' => Some((switch.len() + 1, false)),
        _ => None,
    }
}
