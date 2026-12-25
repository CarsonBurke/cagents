//! A terminal's screen as bytes that draw it again on a new terminal, so a
//! successor daemon shows exactly what its predecessor did.

use ghostty_vt::{
    RenderState, Terminal,
    fmt::{Format, Formatter, FormatterOptions},
    render::CursorVisualStyle,
    screen::{GridRef, Screen},
    selection::Selection,
    style::RgbColor,
    terminal::{Mode, Point, PointCoordinate},
};

/// How many bytes of a copied terminal hold the rows of one byte of its
/// screen here. A styled cell takes four there, a plain one takes one.
const COPY_RATIO: usize = 4;

/// Draws `terminal`'s screen again on a new terminal of the same size: the
/// colors its program set, its scrollback, as much of it as fits in `budget`
/// bytes, then its active area with the cursor, modes and working directory,
/// then its alternate screen if that is showing, then its title, then the
/// sequence or character its output has so far only begun, which the output
/// still to come finishes.
///
/// Draws a copy, so a handover that is refused finds `terminal` as it was. An
/// unfinished sequence too long to have been kept rules a copy out. This is
/// then the last use of `terminal`, which is left on its primary screen.
pub(super) fn screen(terminal: &mut Terminal<'_>, budget: usize) -> Result<Vec<u8>, String> {
    let unfinished = terminal.unfinished_input().unwrap_or_default();
    match terminal.copy(budget.saturating_mul(COPY_RATIO)) {
        Ok(mut copy) => draw(&mut copy, &unfinished, budget, budget),
        Err(_) => draw(terminal, &unfinished, budget, budget),
    }
    .map_err(|error| error.to_string())
}

/// The same in at most `limit` bytes, of a terminal that goes on and is
/// between two sequences. Its scrollback takes up to `scrollback` of them.
pub(super) fn checkpoint(
    terminal: &Terminal<'_>,
    scrollback: usize,
    limit: usize,
) -> Result<Vec<u8>, String> {
    terminal
        .copy(scrollback.saturating_mul(COPY_RATIO))
        .map_err(DrawError::from)
        .and_then(|mut copy| draw(&mut copy, &[], scrollback, limit))
        .map_err(|error| error.to_string())
}

#[derive(Debug)]
enum DrawError {
    Terminal(ghostty_vt::Error),
    TooLarge,
}

impl From<ghostty_vt::Error> for DrawError {
    fn from(error: ghostty_vt::Error) -> Self {
        Self::Terminal(error)
    }
}

impl std::fmt::Display for DrawError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Terminal(error) => write!(f, "format terminal screen: {error}"),
            Self::TooLarge => f.write_str("the terminal's screen is too large to carry"),
        }
    }
}

fn draw(
    terminal: &mut Terminal<'_>,
    unfinished: &[u8],
    scrollback: usize,
    limit: usize,
) -> Result<Vec<u8>, DrawError> {
    // Read first: leaving the alternate screen can end an unfinished title,
    // which would then replace this one.
    let title = title(terminal);
    let mut screen = colors(terminal)?;
    let alternate = match terminal.active_screen()? {
        Screen::Primary => None,
        Screen::Alternate => {
            // Entered the way the program entered it, which on the new
            // terminal saves the primary screen's cursor for the program's
            // exit to restore. Entering it again is then a no-op.
            let mode = if terminal.mode(Mode::ALT_SCREEN_SAVE)? {
                1049
            } else if terminal.mode(Mode::ALT_SCREEN)? {
                1047
            } else {
                47
            };
            let shape = cursor_shape(terminal)?;
            let mut alternate = format!("\x1b[?{mode}h").into_bytes();
            alternate.extend_from_slice(UNTOUCHED);
            alternate.extend_from_slice(shape);
            alternate.extend_from_slice(&active(terminal)?);
            terminal.vt_write(format!("\x1b[?{mode}l").as_bytes());
            Some(alternate)
        }
    };
    let shape = cursor_shape(terminal)?;
    let primary = active(terminal)?;
    let drawn = screen.len()
        + shape.len()
        + primary.len()
        + alternate.as_ref().map_or(0, Vec::len)
        + title.len()
        + unfinished.len();
    let rows = terminal.rows()?;
    // Scrolling the history out of the active area costs a line feed a row.
    let padding = RESET.len() + 2 * usize::from(rows) + HOME.len() + SAVED_CURSOR;
    let room = limit.saturating_sub(drawn + padding);
    let history = history(terminal, scrollback.min(room))?;
    if !history.is_empty() {
        screen.extend_from_slice(&history);
        // Line feeds that scroll the history into scrollback, onto rows
        // that take no colour from the history's last style.
        screen.extend_from_slice(RESET);
        for _ in 0..rows {
            screen.extend_from_slice(NEWLINE);
        }
        screen.extend_from_slice(HOME);
    }
    if alternate.is_none() {
        screen.extend_from_slice(&saved_cursor(terminal)?);
    }
    screen.extend_from_slice(shape);
    screen.extend_from_slice(&primary);
    if let Some(alternate) = alternate {
        screen.extend_from_slice(&alternate);
    }
    screen.extend_from_slice(&title);
    if screen.len() > limit {
        return Err(DrawError::TooLarge);
    }
    if unfinished.len() <= limit - screen.len() {
        screen.extend_from_slice(unfinished);
    }
    Ok(screen)
}

/// The colors a program changed, which a new terminal has at its theme's.
fn colors(terminal: &Terminal<'_>) -> Result<Vec<u8>, ghostty_vt::Error> {
    use std::fmt::Write as _;
    let mut colors = String::new();
    let mut set = |target: std::fmt::Arguments<'_>, color: RgbColor| {
        let RgbColor { r, g, b } = color;
        let _ = write!(colors, "\x1b]{target};rgb:{r:02x}/{g:02x}/{b:02x}\x1b\\");
    };
    let palette = terminal.color_palette()?;
    let default = terminal.default_color_palette()?;
    for (index, (color, default)) in palette.0.into_iter().zip(default.0).enumerate() {
        if color != default {
            set(format_args!("4;{index}"), color);
        }
    }
    for (target, color, default) in [
        (10, terminal.fg_color()?, terminal.default_fg_color()?),
        (11, terminal.bg_color()?, terminal.default_bg_color()?),
        (
            12,
            terminal.cursor_color()?,
            terminal.default_cursor_color()?,
        ),
    ] {
        if let Some(color) = color.filter(|_| color != default) {
            set(format_args!("{target}"), color);
        }
    }
    Ok(colors.into_bytes())
}

/// The sequence that gives the cursor of the screen showing its shape.
fn cursor_shape(terminal: &Terminal<'_>) -> Result<&'static [u8], ghostty_vt::Error> {
    let mut state = RenderState::new()?;
    let rendered = state.update(terminal)?;
    Ok(
        match (rendered.cursor_visual_style()?, rendered.cursor_blinking()?) {
            (CursorVisualStyle::Underline, true) => b"\x1b[3 q",
            (CursorVisualStyle::Underline, false) => b"\x1b[4 q",
            (CursorVisualStyle::Bar, true) => b"\x1b[5 q",
            (CursorVisualStyle::Bar, false) => b"\x1b[6 q",
            (_, true) => b"\x1b[1 q",
            (_, false) => b"\x1b[2 q",
        },
    )
}

/// Saves the cursor where `terminal`'s program last saved it, and returns to
/// the top left. Finds the place by going there, so nothing can be read from
/// the cursor afterwards.
fn saved_cursor(terminal: &mut Terminal<'_>) -> Result<Vec<u8>, ghostty_vt::Error> {
    terminal.vt_write(b"\x1b8");
    let (x, y) = (terminal.cursor_x()?, terminal.cursor_y()?);
    if (x, y) == (0, 0) {
        return Ok(Vec::new());
    }
    let mut saved = format!("\x1b[{};{}H\x1b7", y + 1, x + 1).into_bytes();
    saved.extend_from_slice(HOME);
    debug_assert!(saved.len() <= SAVED_CURSOR);
    Ok(saved)
}

/// The newest scrollback of `terminal` that fits in `budget` bytes, as lines
/// that wrap again at another terminal's width.
pub(super) fn scrolled_out(terminal: &Terminal<'_>, budget: usize) -> Result<Vec<u8>, String> {
    let format = || -> Result<Vec<u8>, ghostty_vt::Error> {
        let rows = u32::try_from(terminal.scrollback_rows()?)
            .map_err(|_| ghostty_vt::Error::InvalidValue)?;
        let Some(last) = rows.checked_sub(1) else {
            return Ok(Vec::new());
        };
        let end = terminal.grid_ref(Point::History(PointCoordinate {
            x: terminal.cols()?.saturating_sub(1),
            y: last,
        }))?;
        if let Some(all) = formatted_history(terminal, 0, &end, Rows::Unwrapped, budget)? {
            return Ok(all);
        }
        Ok(fit_history(terminal, 1..rows, &end, Rows::Unwrapped, budget)?.unwrap_or_default())
    };
    format().map_err(|error| format!("format terminal scrollback: {error}"))
}

/// How [`formatted_history`] ends.
#[derive(Clone, Copy)]
enum Rows {
    /// Each row on a line, for a terminal of the same width.
    Lines,
    /// As `Lines`, then the last row's style.
    LinesAndStyle,
    /// A line that wrapped as one line.
    Unwrapped,
}

const RESET: &[u8] = b"\x1b[0m";
const HOME: &[u8] = b"\x1b[H";
/// Undoes what an alternate screen takes over from the primary one drawn
/// before it, so that its rows land where they were and look as they did.
/// Restoring a cursor that this screen never saved gives it a new one, at the
/// top left; the margins and the scrolling region belong to both screens.
const UNTOUCHED: &[u8] = b"\x1b8\x1b[?69l\x1b[r";
/// The most that saving the cursor somewhere takes.
const SAVED_CURSOR: usize = b"\x1b[65535;65535H\x1b7\x1b[H".len();
const NEWLINE: &[u8] = b"\r\n";
const HISTORY_BLOCK_ROWS: u32 = 16 * 1024;
const HISTORY_SUB_BLOCK_ROWS: u32 = 1024;

/// The active area with everything that is not content: modes, scrolling
/// region, tab stops, keyboard protocols, working directory, cursor style
/// and position. Drawn from the top left.
fn active(terminal: &Terminal<'_>) -> Result<Vec<u8>, ghostty_vt::Error> {
    let last = PointCoordinate {
        x: terminal.cols()?.saturating_sub(1),
        y: u32::from(terminal.rows()?.saturating_sub(1)),
    };
    let start = terminal.grid_ref(Point::Active(PointCoordinate { x: 0, y: 0 }))?;
    let end = terminal.grid_ref(Point::Active(last))?;
    let selection = Selection::new(start, end, false);
    let options = FormatterOptions::new()
        .with_format(Format::Vt)
        .with_selection(&selection)
        .with_style(true)
        .with_hyperlink(true)
        .with_protection(true)
        .with_charsets(true)
        .with_modes(true)
        .with_keyboard(true)
        .with_kitty_keyboard(true)
        .with_scrolling_region(true)
        .with_tabstops(true)
        .with_pwd(true)
        .with_cursor(true);
    // The formatter places the cursor last, and prints a line's last cell
    // again where the next character still has to wrap.
    Formatter::new(terminal, options)?.format_vec()
}

/// The newest scrollback that fits in `budget` bytes, without a final line
/// break. Work backward in blocks aligned to storage pages. Shrink the
/// first overflowing block to find the first row that fits.
fn history(terminal: &Terminal<'_>, budget: usize) -> Result<Vec<u8>, ghostty_vt::Error> {
    let after =
        u32::try_from(terminal.scrollback_rows()?).map_err(|_| ghostty_vt::Error::InvalidValue)?;
    if after == 0 || budget == 0 {
        return Ok(Vec::new());
    }
    let right = terminal.cols()?.saturating_sub(1);
    let end = terminal.grid_ref(Point::History(PointCoordinate {
        x: right,
        y: after - 1,
    }))?;
    if !terminal.has_failed_resize()
        && let Some(history) = history_by_block(terminal, after, end.clone(), right, budget)?
    {
        return Ok(history);
    }
    // A partial resize can leave pages at different widths. Let Ghostty
    // select each interior page at its own width in a single selection.
    if let Some(all) = formatted_history(terminal, 0, &end, Rows::LinesAndStyle, budget)? {
        return Ok(all);
    }
    Ok(fit_history(terminal, 1..after, &end, Rows::LinesAndStyle, budget)?.unwrap_or_default())
}

fn history_by_block<'t>(
    terminal: &'t Terminal<'_>,
    mut after: u32,
    mut end: GridRef<'t>,
    right: u16,
    budget: usize,
) -> Result<Option<Vec<u8>>, ghostty_vt::Error> {
    let mut blocks = Vec::new();
    let mut used = 0;
    let mut block_rows = HISTORY_BLOCK_ROWS;
    loop {
        let page_top = (after - 1).saturating_sub(u32::from(end.page_row()));
        let last_block = blocks.is_empty();
        let separator = if last_block { 0 } else { NEWLINE.len() };
        let rows = if last_block {
            Rows::LinesAndStyle
        } else {
            Rows::Lines
        };
        let Some(remaining) = (budget - used).checked_sub(separator) else {
            break;
        };
        // Ghostty walks the page list from the oldest page to order each
        // selection. Group pages so large histories need fewer such walks.
        let row = after.saturating_sub(block_rows);
        let top = if row == 0 {
            0
        } else if row < page_top {
            let start = terminal.grid_ref(Point::History(PointCoordinate { x: 0, y: row }))?;
            row - u32::from(start.page_row())
        } else {
            page_top
        };

        match formatted_history(terminal, top, &end, rows, remaining)? {
            Some(block) => {
                used += block.len() + separator;
                blocks.push(block);
            }
            None if top < page_top => {
                block_rows = if block_rows == HISTORY_BLOCK_ROWS && after > HISTORY_SUB_BLOCK_ROWS {
                    HISTORY_SUB_BLOCK_ROWS
                } else {
                    0
                };
                continue;
            }
            None => {
                if let Some(page) = fit_history(terminal, top + 1..after, &end, rows, remaining)? {
                    used += page.len() + separator;
                    blocks.push(page);
                }
                break;
            }
        }
        if top == 0 {
            break;
        }
        after = top;
        end = match terminal.grid_ref(Point::History(PointCoordinate {
            x: right,
            y: after - 1,
        })) {
            Ok(end) => end,
            Err(ghostty_vt::Error::InvalidValue) => return Ok(None),
            Err(error) => return Err(error),
        };
    }

    // Untrimmed VT ends each physical row except the last with CRLF.
    // Ghostty closes page-local style and hyperlinks at the end of each
    // storage page. Joining at those same boundaries preserves its output.
    let mut blocks = blocks.into_iter().rev();
    let mut history = blocks.next().unwrap_or_default();
    history
        .try_reserve_exact(used - history.len())
        .map_err(|_| ghostty_vt::Error::OutOfMemory)?;
    for block in blocks {
        history.extend_from_slice(NEWLINE);
        history.extend_from_slice(&block);
    }
    Ok(Some(history))
}

/// Finds the earliest eligible starting row with a fixed endpoint.
fn fit_history(
    terminal: &Terminal<'_>,
    mut tops: std::ops::Range<u32>,
    end: &GridRef<'_>,
    rows: Rows,
    budget: usize,
) -> Result<Option<Vec<u8>>, ghostty_vt::Error> {
    let mut kept = None;
    while tops.start < tops.end {
        let middle = tops.start + (tops.end - tops.start) / 2;
        match formatted_history(terminal, middle, end, rows, budget)? {
            Some(page) => {
                kept = Some(page);
                tops.end = middle;
            }
            None => tops.start = middle + 1,
        }
    }
    Ok(kept)
}

fn formatted_history(
    terminal: &Terminal<'_>,
    top: u32,
    end: &GridRef<'_>,
    rows: Rows,
    budget: usize,
) -> Result<Option<Vec<u8>>, ghostty_vt::Error> {
    let start = terminal.grid_ref(Point::History(PointCoordinate { x: 0, y: top }))?;
    let selection = Selection::new(start, end.clone(), false);
    let restore_cursor_style = matches!(rows, Rows::LinesAndStyle);
    let options = FormatterOptions::new()
        .with_format(Format::Vt)
        .with_unwrap(matches!(rows, Rows::Unwrapped))
        .with_selection(&selection)
        .with_style(restore_cursor_style)
        .with_hyperlink(restore_cursor_style)
        .with_protection(restore_cursor_style);
    Formatter::new(terminal, options)?.format_vec_up_to(budget)
}

/// The title as the sequence that sets it, when there is one. Control
/// characters could end or extend the sequence, so they are left out.
fn title(terminal: &Terminal<'_>) -> Vec<u8> {
    let title: String = terminal
        .title()
        .unwrap_or_default()
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    if title.is_empty() {
        return Vec::new();
    }
    [b"\x1b]2;", title.as_bytes(), b"\x1b\\"].concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostty_vt::TerminalOptions;

    const COLS: u16 = 20;
    const ROWS: u16 = 4;

    fn terminal() -> Terminal<'static> {
        Terminal::new(TerminalOptions {
            cols: COLS,
            rows: ROWS,
            max_scrollback: 10_000,
        })
        .unwrap()
    }

    /// One that keeps what its output leaves unfinished, as a worker's does.
    fn carried_terminal() -> Terminal<'static> {
        let mut terminal = terminal();
        terminal.keep_unfinished_input(1024).unwrap();
        terminal
    }

    /// Everything a person could see of a terminal, and where they would type.
    #[derive(Debug, PartialEq, Eq)]
    struct Seen {
        history: Vec<String>,
        active: Vec<String>,
        cursor: (u16, u16),
        screen: Screen,
        title: String,
        pwd: String,
        /// How keys and pastes reach the program.
        modes: Vec<bool>,
        keyboard: String,
        cursor_shape: &'static [u8],
        colors: Vec<u8>,
    }

    fn row(terminal: &Terminal<'_>, point: impl Fn(u16) -> Point) -> String {
        let mut text = String::new();
        let mut buffer = ['\0'; 16];
        for x in 0..COLS {
            let cell = terminal.grid_ref(point(x)).unwrap();
            match cell.graphemes(&mut buffer).unwrap() {
                0 => text.push(' '),
                count => text.extend(&buffer[..count]),
            }
        }
        text.trim_end().to_owned()
    }

    fn seen(terminal: &Terminal<'_>) -> Seen {
        let history = (0..terminal.scrollback_rows().unwrap() as u32)
            .map(|y| row(terminal, |x| Point::History(PointCoordinate { x, y })))
            .collect();
        let active = (0..u32::from(ROWS))
            .map(|y| row(terminal, |x| Point::Active(PointCoordinate { x, y })))
            .collect();
        Seen {
            history,
            active,
            cursor: (terminal.cursor_x().unwrap(), terminal.cursor_y().unwrap()),
            screen: terminal.active_screen().unwrap(),
            title: terminal.title().unwrap().to_owned(),
            pwd: terminal.pwd().unwrap().to_owned(),
            modes: [
                Mode::BRACKETED_PASTE,
                Mode::DECCKM,
                Mode::CURSOR_VISIBLE,
                Mode::FOCUS_EVENT,
                Mode::NORMAL_MOUSE,
                Mode::SGR_MOUSE,
                Mode::ORIGIN,
            ]
            .into_iter()
            .map(|mode| terminal.mode(mode).unwrap())
            .collect(),
            keyboard: format!("{:?}", terminal.kitty_keyboard_flags().unwrap()),
            cursor_shape: cursor_shape(terminal).unwrap(),
            colors: colors(terminal).unwrap(),
        }
    }

    /// Carries a terminal that was sent `output`, and returns what each side
    /// shows, the successor's after the same `after`.
    fn carried(output: &[u8], after: &[u8]) -> (Seen, Seen, Vec<u8>) {
        let mut original = carried_terminal();
        original.vt_write(output);
        let expected = {
            let mut reference = terminal();
            reference.vt_write(output);
            reference.vt_write(after);
            seen(&reference)
        };
        let before = seen(&original);
        let screen = screen(&mut original, 1 << 20).unwrap();
        assert_eq!(seen(&original), before, "drawing it changed the original");
        let mut successor = terminal();
        successor.vt_write(&screen);
        successor.vt_write(after);
        (expected, seen(&successor), screen)
    }

    fn assert_carried(output: &[u8], after: &[u8]) {
        let (expected, actual, screen) = carried(output, after);
        assert_eq!(expected, actual, "{:?}", String::from_utf8_lossy(&screen));
    }

    #[test]
    fn a_primary_screen_keeps_its_history_apart_from_what_is_showing() {
        assert_carried(
            b"\x1b[31mone\x1b[0m\r\ntwo\r\nthree\r\nfour\r\nfive\r\n$ ",
            b"typed",
        );
        // Cleared: the history stays history, not the top of the screen.
        assert_carried(
            b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\n\x1b[H\x1b[2J$ ",
            b"typed",
        );
        assert_carried(b"$ ", b"typed");
        assert_carried(b"", b"");
        // Blank rows above the prompt, and a line long enough to wrap.
        assert_carried(
            b"one\r\ntwo\r\nthree\r\nfour\r\n\r\n\r\n$ 0123456789abcdefghijklmnopqrstuvwxyz",
            b"!",
        );
    }

    #[test]
    fn modes_scrolling_regions_and_the_working_directory_carry_over() {
        assert_carried(
            b"\x1b]7;file://host/tmp/here\x07\x1b[?2004h\x1b[?1h\x1b[2;3r\x1b[3;1Hin region",
            b"\r\nnext\r\nand next",
        );
        // Mouse and focus reporting, and the kitty keyboard protocol, as a
        // full-screen agent leaves them.
        assert_carried(
            b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?1004h\x1b[?25l\x1b[>5u\x1b[3;4Hagent",
            b"",
        );
        // A custom tab stop still stops a tab, and the cursor stays put.
        assert_carried(b"\x1b[3g\x1b[5G\x1bH\r$ ", b"\tafter tab");
    }

    #[test]
    fn cursor_shapes_and_a_programs_colors_carry_over() {
        // A bar at the prompt, and a block in the editor it started.
        let output = b"\x1b[5 q$ vim\x1b[?1049h\x1b[2 qediting";
        assert_carried(output, b"");
        assert_carried(output, b"\x1b[?1049l");
        assert_carried(b"\x1b[4 q$ ", b"");
        let output = b"\x1b]4;1;rgb:12/34/56\x07\x1b]11;#102030\x07\x1b]12;#abcdef\x07$ ";
        assert_carried(output, b"");
        let (_, themed, _) = carried(output, b"");
        assert_eq!(
            String::from_utf8(themed.colors).unwrap(),
            "\x1b]4;1;rgb:12/34/56\x1b\\\x1b]11;rgb:10/20/30\x1b\\\x1b]12;rgb:ab/cd/ef\x1b\\"
        );
        // What it resets is the theme's again, and is not carried.
        let (_, reset, _) = carried(output, b"\x1b]104\x07\x1b]111\x07\x1b]112\x07");
        assert!(reset.colors.is_empty(), "{:?}", reset.colors);
    }

    #[test]
    fn a_cursor_saved_before_a_carry_is_restored_after_it() {
        assert_carried(
            b"one\r\ntwo\r\nthree\r\nfour\r\n[\x1b7 0%]",
            b"\x1b8 50%\x1b8 100%]",
        );
        assert_carried(b"$ ", b"\x1b8top");
    }

    #[test]
    fn output_carried_partway_through_a_sequence_continues_it() {
        let output = "one\r\n\x1b[31mred\x1b[0m\x1b]2;building\x1b\\ 界\x1b[2;5Hhere\x1b[?2004h";
        for split in 1..output.len() {
            let (before, after) = output.as_bytes().split_at(split);
            assert_carried(before, after);
        }
        // The one lasting harm: a program's exit from its alternate screen
        // that is cut in two leaves the terminal there.
        let output = b"$ vim\x1b[?1049h\x1b[2;3Hediting\x1b[?1049l$ ";
        for split in 1..output.len() {
            let (before, after) = output.split_at(split);
            assert_carried(before, after);
        }
        // A title begun on the alternate screen is not the title yet.
        let (_, carried, _) = carried(b"\x1b]2;old\x1b\\\x1b[?1049h\x1b]2;ne", b"");
        assert_eq!(carried.title, "old");
        // Too long to have been kept, it does not stop the carry, only a
        // checkpoint of a terminal still in use.
        let mut original = carried_terminal();
        original.vt_write(b"shown\x1b]52;c;");
        original.vt_write(&[b'A'; 2048]);
        assert!(checkpoint(&original, 1 << 20, 1 << 20).is_err());
        let mut successor = terminal();
        successor.vt_write(&screen(&mut original, 1 << 20).unwrap());
        assert_eq!(seen(&successor).active[0], "shown");
        assert!(successor.at_ground().unwrap());
    }

    #[test]
    fn a_full_line_wraps_at_the_next_character_after_a_carry() {
        let full = "0123456789abcdefghij";
        assert_eq!(full.len(), usize::from(COLS));
        assert_carried(full.as_bytes(), b"next");
        assert_carried(format!("\x1b[41m{full}\x1b[0m").as_bytes(), b"next");
        assert_carried(format!("{}界", &full[2..]).as_bytes(), b"next");
        // A line drawn exactly to the edge, then ended, takes one row.
        assert_carried(full.as_bytes(), b"\r\nnext");
        assert_carried(format!("\x1b[2;3r\x1b[3;1H{full}").as_bytes(), b"next");
    }

    #[test]
    fn an_alternate_screen_returns_to_the_primary_screen_it_covered() {
        let output = b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\n$ vim\x1b[?1049h\x1b[2;3Hediting";
        assert_carried(output, b"");
        // Quitting shows the primary screen, cursor and all, as it was.
        assert_carried(output, b"\x1b[?1049l typed");
        assert_carried(b"$ less\x1b[?47h\x1b[Hpage", b"\x1b[?47l");
    }

    #[test]
    fn an_alternate_screen_is_drawn_as_if_nothing_came_before_it() {
        // tmux keeps its region set, which leaves out the status line.
        let output = b"$ tmux\x1b[?1049ha\r\nb\r\nc\r\nstatus\x1b[1;3r\x1b[2;2H";
        assert_carried(output, b"");
        assert_carried(output, b"\x1b[3;1H\r\nscrolled");
        assert_carried(output, b"\x1b[r\x1b[?1049l typed");
        assert_carried(b"\x1b[?1049ha\r\nb\r\nc\r\nd\x1b[2;3r\x1b[?6h", b"top");
        assert_carried(
            b"\x1b[?1049ha\r\nb\r\nc\r\nd\x1b[?69h\x1b[3;9s",
            b"wraps here",
        );
        assert_carried(b"$ \x1b[?1047ha\r\nb\r\nc\r\nd\x1b[1;2r", b"");
        // The primary screen was left in red, drawing lines.
        let output = b"\x1b[41m\x1b(0$ \x1b[?1049h\x1b[0m\x1b(Bqqq";
        assert_carried(output, b"");
        assert_carried(output, b"\x1b[?1049lqqq");
        let (_, _, drawn) = carried(output, b"");
        let mut successor = terminal();
        successor.vt_write(&drawn);
        assert_eq!(screen(&mut successor, 1 << 20).unwrap(), drawn);
    }

    #[test]
    fn the_title_carries_over_without_its_control_characters() {
        assert_carried(b"\x1b]2;working\x07$ ", b"");
        let mut original = terminal();
        original.vt_write(b"\x1b]2;a\x1b\\b\x07");
        let screen = screen(&mut original, 1 << 20).unwrap();
        assert!(!screen.contains(&0x07), "{screen:?}");
    }

    #[test]
    fn history_past_the_budget_keeps_its_newest_rows() {
        let mut output = Vec::new();
        for line in 0..1000 {
            output.extend_from_slice(format!("line {line}\r\n").as_bytes());
        }
        let mut original = terminal();
        original.vt_write(&output);
        let screen = screen(&mut original, 4096).unwrap();
        assert!(screen.len() <= 4096);
        let mut successor = terminal();
        successor.vt_write(&screen);
        let seen = seen(&successor);
        assert!(!seen.history.is_empty());
        assert!(seen.history.len() < 1000);
        assert_eq!(seen.history.last().unwrap(), "line 996");
        assert_eq!(seen.active, seen_of(&output).active);
        // A budget too small even for the screen itself refuses.
        assert!(screen_of(&output, 8).is_err());
    }

    #[test]
    fn history_keeps_the_largest_whole_row_suffix_across_pages() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: COLS,
            rows: ROWS,
            max_scrollback: 8 * 1024 * 1024,
        })
        .unwrap();
        terminal.vt_write(b"\x1b[44m\x1b]8;id=fixture;https://example.com/build\x1b\\");
        for line in 0..10_000 {
            if line % 5 == 0 {
                terminal.vt_write(b"\r\n\r\n");
            }
            if line % 4 == 0 {
                terminal.vt_write(b"\x1b[0m\r\n\x1b[44m");
            }
            terminal.vt_write(format!("build line {line:04} has wrapped text 漢\r\n").as_bytes());
        }
        terminal.vt_write(b"\x1b[1\"qprompt");
        let row_end = |y| {
            terminal
                .grid_ref(Point::History(PointCoordinate { x: COLS - 1, y }))
                .unwrap()
        };
        let newest = terminal.scrollback_rows().unwrap() as u32 - 1;
        let end = row_end(newest);
        let first_block = newest + 1 - HISTORY_BLOCK_ROWS;
        let preceding = first_block - u32::from(row_end(first_block).page_row()) - 1;
        let wanted = preceding - u32::from(row_end(preceding).page_row()) / 2;
        assert!(wanted > 0);
        let exact = |first| {
            let start = terminal
                .grid_ref(Point::History(PointCoordinate { x: 0, y: first }))
                .unwrap();
            let selection = Selection::new(start, end.clone(), false);
            let options = FormatterOptions::new()
                .with_format(Format::Vt)
                .with_selection(&selection)
                .with_style(true)
                .with_hyperlink(true)
                .with_protection(true);
            Formatter::new(&terminal, options)
                .unwrap()
                .format_vec()
                .unwrap()
        };
        let expected = exact(wanted);
        assert!(exact(wanted - 1).len() > expected.len());
        let carried = history(&terminal, expected.len()).unwrap();
        assert_eq!(carried.len(), expected.len());
        assert!(carried == expected, "page splitting changed the VT output");
        assert!(terminal.resize(0, ROWS, 9, 18).is_err());
        assert!(terminal.has_failed_resize());
        let carried = history(&terminal, expected.len()).unwrap();
        assert_eq!(carried.len(), expected.len());
        assert!(
            carried == expected,
            "failed resize changed the carried suffix"
        );
    }

    fn seen_of(output: &[u8]) -> Seen {
        let mut terminal = terminal();
        terminal.vt_write(output);
        seen(&terminal)
    }

    fn screen_of(output: &[u8], budget: usize) -> Result<Vec<u8>, String> {
        let mut terminal = terminal();
        terminal.vt_write(output);
        screen(&mut terminal, budget)
    }
}
