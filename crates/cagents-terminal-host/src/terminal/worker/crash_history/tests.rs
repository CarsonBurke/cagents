use super::*;
use ghostty_vt::{
    TerminalOptions,
    screen::Screen,
    terminal::{Mode, Point, PointCoordinate},
};
use std::io::Write;

const COLUMNS: u16 = 20;
const ROWS: u16 = 4;

fn size() -> PtySize {
    PtySize {
        rows: ROWS,
        cols: COLUMNS,
        pixel_width: 200,
        pixel_height: 80,
    }
}

fn terminal_size() -> TerminalSize {
    TerminalSize {
        columns: COLUMNS,
        rows: ROWS,
        cell_width_px: 10,
        cell_height_px: 20,
    }
}

fn terminal() -> Terminal<'static> {
    Terminal::new(TerminalOptions {
        cols: COLUMNS,
        rows: ROWS,
        max_scrollback: 64 << 20,
    })
    .unwrap()
}

/// A holder's history and a daemon's view of it.
fn shared() -> (History, Arc<History>) {
    let holder = History::create(size()).unwrap();
    let daemon = History::open(holder.fd().try_clone_to_owned().unwrap()).unwrap();
    (holder, Arc::new(daemon))
}

fn pipe() -> (File, io::PipeWriter) {
    let (read, write) = io::pipe().unwrap();
    (File::from(OwnedFd::from(read)), write)
}

#[track_caller]
fn glyph(terminal: &Terminal<'_>, x: u16, y: u32) -> char {
    let cell = terminal
        .grid_ref(Point::Active(PointCoordinate { x, y }))
        .unwrap();
    let mut buf = [' '; 4];
    assert_eq!(cell.graphemes(&mut buf).unwrap(), 1);
    buf[0]
}

fn row(terminal: &Terminal<'_>, point: impl Fn(u16) -> Point) -> String {
    let mut text = String::new();
    let mut buffer = ['\0'; 16];
    for x in 0..COLUMNS {
        match terminal.grid_ref(point(x)).unwrap().graphemes(&mut buffer) {
            Ok(0) | Err(_) => text.push(' '),
            Ok(count) => text.extend(&buffer[..count]),
        }
    }
    text.trim_end().to_owned()
}

/// Every row a person could scroll to, oldest first.
fn rows(terminal: &Terminal<'_>) -> Vec<String> {
    let history = terminal.scrollback_rows().unwrap() as u32;
    (0..history)
        .map(|y| row(terminal, |x| Point::History(PointCoordinate { x, y })))
        .chain(
            (0..u32::from(terminal.rows().unwrap()))
                .map(|y| row(terminal, |x| Point::Active(PointCoordinate { x, y }))),
        )
        .collect()
}

/// What a checkpoint would keep of `terminal`: all it shows, with its styles,
/// modes and cursor, and its newest scrollback.
fn drawn(terminal: &Terminal<'_>) -> String {
    let drawn = carry::checkpoint(terminal, CHECKPOINT_SCROLLBACK, BASELINE).unwrap();
    String::from_utf8(drawn).unwrap()
}

fn resize(recorder: &mut Recorder, parser: &mut Terminal<'_>, columns: u16, rows: u16) {
    let size = TerminalSize {
        columns,
        rows,
        ..terminal_size()
    };
    recorder.resize(size);
    parser
        .resize(columns, rows, size.cell_width_px, size.cell_height_px)
        .unwrap();
}

/// Read `bytes` from the PTY and parse them as the worker would.
fn emit(
    recorder: &mut Recorder,
    parser: &mut Terminal<'_>,
    pipe: &(File, io::PipeWriter),
    bytes: &[u8],
) {
    for piece in bytes.chunks(8 << 10) {
        (&pipe.1).write_all(piece).unwrap();
        let mut read = 0;
        while read < piece.len() {
            let PtyMessage::Bytes(chunk) = recorder.history().read(&pipe.0, 4096).unwrap() else {
                panic!("expected bytes");
            };
            parser.vt_write(&chunk);
            recorder.parsed(&chunk);
            recorder.checkpoint(
                parser,
                TerminalSize {
                    columns: parser.cols().unwrap(),
                    rows: parser.rows().unwrap(),
                    ..terminal_size()
                },
            );
            read += chunk.len();
        }
    }
}

#[test]
fn reload_preserves_resize_mode_and_parser_state_across_both_output_seams() {
    let (holder, daemon) = shared();
    let (read, mut write) = pipe();
    let mut recorder = Recorder::new(Arc::clone(&daemon), 0);
    let primary = b"primary";
    write.write_all(primary).unwrap();
    assert!(
        matches!(daemon.read(&read, 4096).unwrap(), PtyMessage::Bytes(bytes) if bytes == primary)
    );
    recorder.parsed(primary);
    recorder.resize(TerminalSize {
        columns: 24,
        rows: 6,
        cell_width_px: 10,
        cell_height_px: 20,
    });
    // A 1049 set command is incomplete at the crash, and the UTF-8
    // character on the alternate screen is incomplete at adoption.
    let prefix = b"\x1b[?10";
    write.write_all(prefix).unwrap();
    assert!(
        matches!(daemon.read(&read, 4096).unwrap(), PtyMessage::Bytes(bytes) if bytes == prefix)
    );
    recorder.parsed(prefix);

    let queued = b"49";
    write.write_all(queued).unwrap();
    assert!(
        matches!(daemon.read(&read, 4096).unwrap(), PtyMessage::Bytes(bytes) if bytes == queued)
    );
    drop((recorder, daemon));

    let detached = b"h\x1b[H\x1b[?2004h\xe7\x95";
    let successor = Arc::new(History::open(holder.fd().try_clone_to_owned().unwrap()).unwrap());
    let mut parser = terminal();
    let (mut recorder, _, unread) = Recorder::replay(Arc::clone(&successor), &mut parser).unwrap();
    assert_eq!(recorder.offset, primary.len() + prefix.len());
    assert_eq!(unread, queued);
    assert_eq!((parser.cols().unwrap(), parser.rows().unwrap()), (24, 6));
    assert_eq!(parser.active_screen().unwrap(), Screen::Primary);
    let commit = holder.commit_detached(detached);
    holder.rollback_detached(commit);
    assert_eq!(holder.available(), Some(primary.len() + prefix.len() + 2));
    holder.commit_detached(detached);
    parser.vt_write(&unread);
    recorder.parsed(&unread);
    parser.vt_write(detached);
    recorder.parsed(detached);
    assert_eq!(parser.active_screen().unwrap(), Screen::Alternate);
    assert!(parser.mode(Mode::BRACKETED_PASTE).unwrap());
    assert!(!parser.at_ground().unwrap());

    let live = b"\x8c";
    write.write_all(live).unwrap();
    let PtyMessage::Bytes(bytes) = successor.read(&read, 4096).unwrap() else {
        panic!("expected live bytes");
    };
    parser.vt_write(&bytes);
    recorder.parsed(&bytes);
    assert!(parser.at_ground().unwrap());
    assert_eq!(glyph(&parser, 0, 0), '界');
    assert_eq!(parser.cursor_x().unwrap(), 2);
    drop((recorder, successor));

    let mut parser = terminal();
    holder.replay(&mut parser).unwrap();
    assert_eq!(glyph(&parser, 0, 0), '界');
    assert_eq!(parser.cursor_x().unwrap(), 2);
    parser.vt_write(b"\x1b[?1049l");
    assert_eq!(parser.active_screen().unwrap(), Screen::Primary);
    assert_eq!(glyph(&parser, 0, 0), 'p');
    assert_eq!(parser.cursor_x().unwrap(), 7);
}

#[test]
fn checkpoints_keep_the_newest_output_after_many_rings_of_it() {
    let (holder, daemon) = shared();
    let pipe = pipe();
    let mut recorder = Recorder::new(daemon, 0);
    let mut live = terminal();
    let line = |index: usize| format!("\x1b[1;3{}mline {index:07}\x1b[0m\r\n", index % 8);
    let mut index = 0;
    // Split sequences and characters across reads so checkpoints have to
    // wait for the parser to finish them.
    while recorder.offset < 3 * RING {
        let mut chunk = String::new();
        for _ in 0..97 {
            chunk.push_str(&line(index));
            index += 1;
        }
        chunk.push('界');
        emit(
            &mut recorder,
            &mut live,
            &pipe,
            &chunk.as_bytes()[..chunk.len() - 1],
        );
        emit(
            &mut recorder,
            &mut live,
            &pipe,
            &chunk.as_bytes()[chunk.len() - 1..],
        );
        emit(&mut recorder, &mut live, &pipe, b"\r\n");
    }
    // The screen changes after the newest checkpoint.
    resize(&mut recorder, &mut live, 24, 6);
    emit(&mut recorder, &mut live, &pipe, b"after resize");
    drop(recorder);

    assert!(
        holder.origin() > RING,
        "the ring has been replaced by checkpoints"
    );
    let mut recovered = terminal();
    let (_, size, unread) = holder.replay(&mut recovered).unwrap();
    assert!(unread.is_empty());
    assert_eq!((size.columns, size.rows), (24, 6));
    let recovered_rows = rows(&recovered);
    let live_rows = rows(&live);
    assert!(
        recovered_rows.len() > 4_000,
        "kept {} rows",
        recovered_rows.len()
    );
    assert_eq!(
        recovered_rows[..],
        live_rows[live_rows.len() - recovered_rows.len()..]
    );
    assert!(recovered_rows.contains(&"after resize".to_owned()));
}

#[test]
fn a_full_screen_program_comes_back_with_the_screen_it_covers() {
    let (holder, daemon) = shared();
    let pipe = pipe();
    let mut recorder = Recorder::new(daemon, 0);
    let mut live = terminal();
    for index in 0..200 {
        let line = format!("\x1b[3{}mline {index}\x1b[0m\r\n", index % 8);
        emit(&mut recorder, &mut live, &pipe, line.as_bytes());
    }
    // It starts at a prompt with a bar for a cursor, and has its own keys,
    // mouse reports and colors.
    emit(
        &mut recorder,
        &mut live,
        &pipe,
        b"\x1b[5 q$ top\x1b[?1049h\x1b[?1h\x1b[>5u\x1b[?1000h\x1b[?1006h\x1b[?25l\x1b[2 q\
          \x1b]11;rgb:10/20/30\x1b\\",
    );
    let covered = live.copy(1 << 20).unwrap();
    let mut index = 0;
    while recorder.offset < 3 * RING {
        // Drawn to the last column, where the cursor stays.
        let mut frames = String::new();
        for _ in 0..200 {
            frames.push_str("\x1b[H");
            for row in 0..ROWS {
                let text = format!("{row:2} frame {index:010}");
                frames.push_str(&format!("\x1b[{};1H\x1b[4{}m{text}", row + 1, index % 8));
                assert_eq!(text.len(), usize::from(COLUMNS) - 1);
                frames.push('|');
            }
            index += 1;
        }
        emit(&mut recorder, &mut live, &pipe, frames.as_bytes());
    }
    assert!(
        holder.origin() > RING,
        "the ring has been replaced by checkpoints"
    );
    assert_eq!(live.active_screen().unwrap(), Screen::Alternate);
    resize(&mut recorder, &mut live, 24, 6);
    emit(&mut recorder, &mut live, &pipe, b"\x1b[6;1Hresized");
    drop(recorder);

    let mut recovered = terminal();
    holder.replay(&mut recovered).unwrap();
    assert_eq!(recovered.active_screen().unwrap(), Screen::Alternate);
    assert_eq!(rows(&recovered), rows(&live));
    assert_eq!(drawn(&recovered), drawn(&live));
    // Quitting shows all that was there before, and nothing of the program.
    let mut before = covered;
    before.resize(24, 6, 10, 20).unwrap();
    let quit = b"\x1b[<u\x1b[?1l\x1b[?1000l\x1b[?1006l\x1b[?25h\x1b]111\x1b\\\x1b[?1049l\r\n$ ";
    for terminal in [&mut recovered, &mut live, &mut before] {
        terminal.vt_write(quit);
        assert_eq!(terminal.active_screen().unwrap(), Screen::Primary);
        assert!(rows(terminal).contains(&"line 0".to_owned()));
        assert!(rows(terminal).contains(&"$ top".to_owned()));
    }
    assert_eq!(drawn(&recovered), drawn(&live));
    assert_eq!(drawn(&recovered), drawn(&before));
}

#[test]
fn a_screen_in_many_colors_leaves_room_for_the_scrollback() {
    let (holder, daemon) = shared();
    let pipe = pipe();
    let mut recorder = Recorder::new(daemon, 0);
    let mut live = terminal();
    let (columns, lines) = (200, 60);
    resize(&mut recorder, &mut live, columns, lines);
    for index in 0..200 {
        let line = format!("line {index}\r\n");
        emit(&mut recorder, &mut live, &pipe, line.as_bytes());
    }
    emit(&mut recorder, &mut live, &pipe, b"\x1b[?1049h");
    for frame in 0..4_u32 {
        for y in 0..u32::from(lines) {
            let mut row = format!("\x1b[{};1H", y + 1);
            for x in 0..u32::from(columns) {
                let [red, green, blue, _] = (frame * 977 + y * 4099 + x * 257).to_le_bytes();
                row.push_str(&format!(
                    "\x1b[38;2;{red};{green};{blue};48;2;{blue};{red};{green}m\u{2580}"
                ));
            }
            emit(&mut recorder, &mut live, &pipe, row.as_bytes());
        }
    }
    drop(recorder);
    assert!(holder.origin() > RING);
    let mut recovered = terminal();
    holder.replay(&mut recovered).unwrap();
    let drawn_again = drawn(&recovered);
    assert!(
        drawn_again.len() > 2 * CHECKPOINT_SCROLLBACK,
        "{}",
        drawn_again.len()
    );
    assert!(drawn_again == drawn(&live), "the screen changed");
    recovered.vt_write(b"\x1b[?1049l");
    assert!(rows(&recovered).contains(&"line 0".to_owned()));
}

#[test]
fn a_quiet_terminal_can_be_resized_any_number_of_times() {
    let (holder, daemon) = shared();
    let pipe = pipe();
    let mut recorder = Recorder::new(daemon, 0);
    let mut live = terminal();
    emit(
        &mut recorder,
        &mut live,
        &pipe,
        b"kept\r\n$ less\x1b[?1049h",
    );
    for index in 0..4 * MAX_CHANGES as u16 {
        resize(&mut recorder, &mut live, 20 + index % 40, 4 + index % 7);
        emit(&mut recorder, &mut live, &pipe, b"\x1b[H\x1b[2Jpage");
        assert!(holder.available().is_some());
    }
    let mut recovered = terminal();
    holder.replay(&mut recovered).unwrap();
    assert_eq!(drawn(&recovered), drawn(&live));
    recovered.vt_write(b"\x1b[?1049l");
    assert_eq!(rows(&recovered)[..2], ["kept", "$ less"]);
}

#[test]
fn a_theme_change_keeps_the_history_and_the_colors_a_program_set() {
    use super::super::{TerminalTheme, apply_theme};
    let (holder, daemon) = shared();
    let pipe = pipe();
    let mut recorder = Recorder::new(daemon, 0);
    let mut live = terminal();
    apply_theme(&mut live, TerminalTheme::Light).unwrap();
    emit(
        &mut recorder,
        &mut live,
        &pipe,
        b"\x1b]4;1;rgb:12/34/56\x1b\\\x1b]10;rgb:ab/cd/ef\x1b\\\x1b[31mred\x1b[0m",
    );
    apply_theme(&mut live, TerminalTheme::Dark).unwrap();
    emit(&mut recorder, &mut live, &pipe, b"\x1b]110\x1b\\ plain");
    let mut recovered = terminal();
    apply_theme(&mut recovered, TerminalTheme::Dark).unwrap();
    holder.replay(&mut recovered).unwrap();
    assert_eq!(drawn(&recovered), drawn(&live));
    assert_eq!(recovered.fg_color().unwrap(), live.fg_color().unwrap());
    assert_eq!(
        recovered.color_palette().unwrap(),
        live.color_palette().unwrap()
    );
}

#[test]
fn an_overrun_ring_waits_for_the_next_checkpoint() {
    let (holder, daemon) = shared();
    let pipe = pipe();
    let mut recorder = Recorder::new(daemon, 0);
    let mut parser = terminal();
    // An unfinished APC string holds every checkpoint back.
    emit(&mut recorder, &mut parser, &pipe, b"before\r\n\x1b_");
    let filler = vec![b'x'; 64 << 10];
    while recorder.offset <= RING {
        emit(&mut recorder, &mut parser, &pipe, &filler);
    }
    assert_eq!(holder.available(), None);
    emit(&mut recorder, &mut parser, &pipe, b"\x1b\\after");
    assert!(holder.available().is_some());
    let mut recovered = terminal();
    holder.replay(&mut recovered).unwrap();
    assert_eq!(rows(&recovered)[..2], ["before", "after"]);
}

#[test]
fn a_history_that_cannot_be_replayed_starts_again_at_the_next_checkpoint() {
    let (holder, daemon) = shared();
    let pipe = pipe();
    let mut recorder = Recorder::new(Arc::clone(&daemon), 0);
    let mut parser = terminal();
    emit(&mut recorder, &mut parser, &pipe, b"kept\r\n");
    recorder.invalidate();
    assert_eq!(holder.available(), None);
    recorder.checkpoint(&parser, terminal_size());
    let mut recovered = terminal();
    holder.replay(&mut recovered).unwrap();
    assert_eq!(rows(&recovered)[0], "kept");

    // An adopter that could not replay starts counting again. The holder
    // commits detached output, which the adopter parses before live output.
    daemon.header().reading.store(true, Ordering::Release);
    drop(recorder);
    assert_eq!(holder.available(), None);
    daemon.rebase();
    let mut parser = terminal();
    let mut recorder = Recorder::new(Arc::clone(&daemon), daemon.written());
    recorder.checkpoint(&parser, terminal_size());
    holder.commit_detached(b"detached\r\n");
    parser.vt_write(b"detached\r\n");
    recorder.parsed(b"detached\r\n");
    emit(&mut recorder, &mut parser, &pipe, b"live");
    let mut recovered = terminal();
    holder.replay(&mut recovered).unwrap();
    assert_eq!(rows(&recovered)[..2], ["detached", "live"]);
}

#[test]
fn an_interrupted_read_or_exhausted_budget_refuses_a_partial_history() {
    let history = History::create(size()).unwrap();
    history.header().reading.store(true, Ordering::Release);
    assert!(history.available().is_none());
    assert!(history.replay(&mut terminal()).is_err());
    history.reset(terminal_size(), &[]);
    for _ in 0..=MAX_CHANGES {
        history.record(0, Geometry::from(terminal_size()));
    }
    assert!(history.available().is_none());
    history.reset(terminal_size(), &[]);
    let commit = history.commit_detached(&vec![b'x'; RING + 1]);
    assert!(history.available().is_none());
    history.rollback_detached(commit);
    assert!(
        history.available().is_none(),
        "the overrun replaced needed bytes"
    );
    history.reset(terminal_size(), &vec![b'x'; BASELINE + 1]);
    assert!(history.available().is_none());
}

#[test]
fn a_checkpoint_keeps_a_wrap_pending_at_the_last_column() {
    let (holder, daemon) = shared();
    let pipe = pipe();
    let mut recorder = Recorder::new(daemon, 0);
    let mut parser = terminal();
    recorder.invalidate();
    emit(&mut recorder, &mut parser, &pipe, &[b'a'; COLUMNS as usize]);
    assert_eq!(holder.available(), Some(usize::from(COLUMNS)));
    let mut recovered = terminal();
    holder.replay(&mut recovered).unwrap();
    for terminal in [&mut recovered, &mut parser] {
        terminal.vt_write(b"b");
        assert_eq!(
            rows(terminal)[..2],
            ["a".repeat(COLUMNS.into()), "b".into()]
        );
    }
}

#[test]
fn adoption_checkpoint_recovers_invalid_history_with_large_detached_double_crash() {
    let (holder, daemon) = shared();
    daemon.header().reading.store(true, Ordering::Release);
    assert_eq!(holder.available(), None);

    // Adopter 1 rebases and publishes a baseline right before CommitAdoption
    // folds 600 KiB of detached output into the ring.
    daemon.rebase();
    let mut parser = terminal();
    parser.vt_write(b"baseline-marker\r\n");
    let mut recorder = Recorder::new(Arc::clone(&daemon), daemon.written());
    let mut detached = vec![b'd'; 600 << 10];
    detached.extend_from_slice(b"\r\nSURVIVED_600K\r\n");
    recorder.checkpoint_for_adoption(&parser, terminal_size(), detached.len());
    assert_eq!(holder.available(), Some(0));

    holder.commit_detached(&detached);
    // Simulate a second crash immediately after CommitAdoption.
    drop(recorder);
    assert_eq!(holder.available(), Some(detached.len()));

    let mut recovered = terminal();
    let (_, _, unread) = holder.replay(&mut recovered).unwrap();
    recovered.vt_write(&unread);
    assert!(
        rows(&recovered)
            .iter()
            .any(|line| line.contains("SURVIVED_600K")),
        "double crash after invalid history lost detached output: {:?}",
        rows(&recovered)
    );
}

#[test]
fn adoption_checkpoint_prevents_ring_overflow_on_valid_history_double_crash() {
    let (holder, daemon) = shared();
    let pipe = pipe();
    let mut recorder = Recorder::new(Arc::clone(&daemon), 0);
    let mut parser = terminal();
    // Emit 450 KiB (below CHECKPOINT_INTERVAL = 512 KiB), so origin remains 0.
    let mut pre_crash = vec![b'a'; 450 << 10];
    pre_crash.extend_from_slice(b"\r\nPRE_CRASH\r\n");
    emit(&mut recorder, &mut parser, &pipe, &pre_crash);
    assert_eq!(holder.origin(), 0);
    assert_eq!(holder.available(), Some(pre_crash.len()));
    drop(recorder);

    // Adopter 1 replays the valid 450 KiB history; 700 KiB detached output
    // would overflow RING (1 MiB) unless checkpoint_for_adoption advances the
    // baseline before CommitAdoption.
    let mut adopter_parser = terminal();
    let (mut adopter_recorder, size, unread) =
        Recorder::replay(Arc::clone(&daemon), &mut adopter_parser).unwrap();
    assert!(unread.is_empty());
    let mut detached = vec![b'b'; 700 << 10];
    detached.extend_from_slice(b"\r\nDETACHED_700K\r\n");
    adopter_recorder.checkpoint_for_adoption(&adopter_parser, size, detached.len());
    assert_eq!(holder.origin(), pre_crash.len());

    holder.commit_detached(&detached);
    // Double crash immediately after CommitAdoption.
    drop(adopter_recorder);
    assert_eq!(holder.available(), Some(pre_crash.len() + detached.len()));

    let mut recovered = terminal();
    let (_, _, unread) = holder.replay(&mut recovered).unwrap();
    recovered.vt_write(&unread);
    assert!(
        rows(&recovered)
            .iter()
            .any(|line| line.contains("DETACHED_700K")),
        "double crash after valid 450 KiB + 700 KiB overflow lost detached output: {:?}",
        rows(&recovered)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn open_rejects_regular_file_of_mapping_size() {
    let file = tempfile::tempfile().unwrap();
    file.set_len(expected_file_len().unwrap()).unwrap();
    let error = match History::open(OwnedFd::from(file)) {
        Ok(_) => panic!("regular vnode descriptor must be rejected"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}
