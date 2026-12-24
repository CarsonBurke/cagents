//! What a terminal that starts in place of another shows first: the end of
//! what the other printed, as after the computer restarted.

use super::*;

/// The end of the other's transcript that is read, and drawn again.
const READ: u64 = 256 << 10;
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
        let (printed, unrecorded) = match end_of(own) {
            Some(printed) => (printed, false),
            None => {
                let other = own.with_file_name(format!("{}.log", session.predecessor?));
                (end_of(&other)?, true)
            }
        };
        match draw(&printed, options) {
            Ok(drawn) => drawn.map(|drawn| Self { drawn, unrecorded }),
            Err(error) => {
                tracing::warn!(%error, terminal = %session.id, "could not draw earlier terminal output");
                None
            }
        }
    }
}

/// The end of a transcript, from a line's start; `None` if it says nothing.
fn end_of(path: &std::path::Path) -> Option<Vec<u8>> {
    let read = || {
        let file = crate::secure_file::open_existing_private_file_readonly(path)?;
        let length = file.metadata()?.len();
        let start = length.saturating_sub(READ);
        let mut end = vec![0; (length - start) as usize];
        file.read_exact_at(&mut end, start)?;
        Ok::<_, std::io::Error>((start > 0, end))
    };
    match read() {
        Ok((cut, mut end)) => {
            if cut {
                let line = end.iter().position(|&byte| byte == b'\n')?;
                end.drain(..=line);
            }
            (!end.is_empty()).then_some(end)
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
    let rows = options.rows;
    let mut screen = Terminal::new(options).map_err(|error| error.to_string())?;
    screen.vt_write(since_full_screen(printed));
    // Back to a plain primary screen, whatever was running, with all of it
    // scrolled out.
    screen.vt_write(b"\x18\x1b[?1049l\x1b[?6l\x1b[?69l\x1b[r\x1b[0m\x1b]8;;\x1b\\");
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

/// `printed` from where the program that filled the screen left it, if it
/// starts inside of one: what that drew belongs on a screen of its own.
fn since_full_screen(printed: &[u8]) -> &[u8] {
    const SWITCHES: [&[u8]; 3] = [b"\x1b[?1049", b"\x1b[?1047", b"\x1b[?47"];
    let first = printed.iter().enumerate().find_map(|(at, &byte)| {
        if byte != b'\x1b' {
            return None;
        }
        let rest = &printed[at..];
        let switch = SWITCHES
            .into_iter()
            .find(|switch| rest.starts_with(switch))?;
        Some((at + switch.len() + 1, *rest.get(switch.len())?))
    });
    match first {
        Some((after, b'l')) => &printed[after..],
        _ => printed,
    }
}
