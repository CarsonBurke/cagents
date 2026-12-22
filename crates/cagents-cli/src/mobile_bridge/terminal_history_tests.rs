use std::{
    os::unix::net::UnixListener,
    sync::{Mutex, MutexGuard},
};

use cagents::{
    agent::ActivityState,
    terminal::{
        ScrollSnapshot,
        ipc::{
            ClientEnvelope, ClientRequest, FrameError, ServerMessage, ServerResponse,
            TerminalScroll, TerminalSnapshot, read_frame,
        },
    },
};

use super::*;
use crate::mobile_bridge::{
    Lines,
    terminal::tests::{FakeDaemon, accept_watch, claim, frame, next_line, proof},
};

/// A terminal `HEIGHT` rows tall, as the daemon shows it to one client.
struct Terminal {
    printed: Vec<String>,
    /// How many rows it keeps, and has dropped to.
    keeps: usize,
    dropped: usize,
    /// The client's top row, unless it follows the bottom.
    top: Option<usize>,
    /// The rows printed each time the client scrolls, before it does.
    busy: usize,
    alternate_screen: bool,
    generation: u64,
    /// How many times the daemon goes away rather than scroll.
    drops: usize,
}

const HEIGHT: usize = 10;

impl Terminal {
    fn new(rows: usize) -> Arc<Mutex<Self>> {
        let mut terminal = Self {
            printed: Vec::new(),
            keeps: usize::MAX,
            dropped: 0,
            top: None,
            busy: 0,
            alternate_screen: false,
            generation: 1,
            drops: 0,
        };
        terminal.print(rows);
        Arc::new(Mutex::new(terminal))
    }

    fn print(&mut self, rows: usize) {
        for _ in 0..rows {
            let row = self.dropped + self.printed.len();
            self.printed.push(format!("row {row}"));
        }
        // A client that scrolled up stays at its rows, or at the first left.
        let dropped = self.printed.len().saturating_sub(self.keeps);
        self.printed.drain(..dropped);
        self.dropped += dropped;
        self.top = self.top.map(|top| top.saturating_sub(dropped));
    }

    fn bottom(&self) -> usize {
        self.printed.len() - HEIGHT
    }

    fn scroll(&mut self, scroll: TerminalScroll) {
        self.print(self.busy);
        self.top = match scroll {
            TerminalScroll::Bottom => None,
            TerminalScroll::Row(row) => Some(row as usize),
            other => panic!("{other:?}"),
        }
        .filter(|top| *top < self.bottom());
        self.generation += 1;
    }

    fn snapshot(&self) -> RenderSnapshot {
        let top = self.top.unwrap_or(self.bottom());
        let rows: Vec<_> = self.printed[top..top + HEIGHT]
            .iter()
            .map(String::as_str)
            .collect();
        RenderSnapshot {
            scroll: ScrollSnapshot {
                total: self.printed.len() as u64,
                offset: top as u64,
                len: HEIGHT as u64,
                alternate_screen: self.alternate_screen,
                ..ScrollSnapshot::default()
            },
            ..frame(self.generation, &rows)
        }
    }
}

/// The history a phone reads of `terminal`, and what it is answered.
struct Phone {
    session: TerminalId,
    history: History,
    outbox: Outbox,
    lines: Lines,
    terminal: Arc<Mutex<Terminal>>,
    dir: tempfile::TempDir,
}

impl Phone {
    fn reading(terminal: Arc<Mutex<Terminal>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = cagents::descriptor::bind(&socket).unwrap();
        let session = TerminalId::new();
        let served = terminal.clone();
        thread::spawn(move || serve(&listener, session, &served));
        let (outbox, lines) = Outbox::new();
        Self {
            session,
            history: History::start(session, socket, proof(), claim()).unwrap(),
            outbox,
            lines,
            terminal,
            dir,
        }
    }

    /// Follows the terminal anew, as after the phone was locked.
    fn watch_again(&mut self) {
        let socket = self.dir.path().join("daemon.sock");
        self.history = History::start(self.session, socket, proof(), claim()).unwrap();
    }

    fn terminal(&self) -> MutexGuard<'_, Terminal> {
        self.terminal.lock().unwrap()
    }

    /// Reads the page above `above`, or the latest.
    fn read(
        &self,
        above: Option<&api::TerminalHistory>,
    ) -> Result<api::TerminalHistory, api::ErrorCode> {
        let above = above.map(|page| {
            let place = page.above.as_deref().expect("more above");
            place.parse().expect("a place")
        });
        self.history.read(7, above, self.outbox.clone());
        match next_line(&self.lines) {
            api::ServerLine::Ok { id: 7, reply } => Ok(*reply.history.expect("the history")),
            api::ServerLine::Error { id: Some(7), error } => Err(error.code),
            other => panic!("{other:?}"),
        }
    }
}

/// Serves each client that follows `session`, until it goes, which it can do
/// before it has read every answer.
fn serve(listener: &UnixListener, session: TerminalId, terminal: &Mutex<Terminal>) {
    loop {
        let mut daemon = accept_watch(listener, proof(), session, ActivityState::Working);
        // Each client has a place of its own, at the bottom to begin with.
        terminal.lock().unwrap().top = None;
        let _ = serve_client(&mut daemon, session, terminal);
    }
}

/// Answers one client until it goes, or the daemon does.
fn serve_client(
    daemon: &mut FakeDaemon,
    session: TerminalId,
    terminal: &Mutex<Terminal>,
) -> Result<(), FrameError> {
    let redraw = |terminal: &Terminal| ServerMessage::Redraw {
        terminal_id: session,
        generation: terminal.generation,
    };
    let answer = |response| ServerMessage::Response { response };
    daemon.try_send(None, redraw(&terminal.lock().unwrap()))?;
    while let Some(request) = read_frame::<ClientEnvelope>(&mut daemon.stream)? {
        let id = Some(request.request_id);
        match request.request {
            ClientRequest::Snapshot { .. } => {
                let snapshot = TerminalSnapshot::full(&terminal.lock().unwrap().snapshot());
                daemon.try_send(
                    id,
                    answer(ServerResponse::Snapshot {
                        terminal_id: session,
                        snapshot: Some(snapshot),
                    }),
                )?;
            }
            ClientRequest::Scroll { scroll, .. } => {
                let redraw = {
                    let mut terminal = terminal.lock().unwrap();
                    if terminal.drops > 0 {
                        terminal.drops -= 1;
                        return Ok(());
                    }
                    terminal.scroll(scroll);
                    redraw(&terminal)
                };
                daemon.try_send(id, answer(ServerResponse::Accepted))?;
                daemon.try_send(None, redraw)?;
            }
            _ => daemon.try_send(id, answer(ServerResponse::Accepted))?,
        }
    }
    Ok(())
}

fn rows(range: std::ops::Range<usize>) -> Vec<String> {
    range.map(|row| format!("row {row}")).collect()
}

/// Reads up from `latest` to the first row, and says how many pages it took.
fn read_up(phone: &Phone, latest: api::TerminalHistory) -> (Vec<String>, usize) {
    let mut read = latest.lines.clone();
    let mut last = latest;
    let mut pages = 1;
    while last.above.is_some() {
        last = phone.read(Some(&last)).unwrap();
        assert!(last.lines.len() < PAGE_ROWS + HEIGHT);
        read.splice(0..0, last.lines.iter().cloned());
        pages += 1;
        // What it prints meanwhile is below, and moves nothing.
        phone.terminal().print(3);
    }
    (read, pages)
}

#[test]
fn pages_join_from_the_screen_up_to_the_first_row() {
    let phone = Phone::reading(Terminal::new(500));
    let latest = phone.read(None).unwrap();
    assert_eq!(latest.columns, 80);
    assert!(latest.lines.ends_with(&rows(490..500)));
    assert_eq!(read_up(&phone, latest), (rows(0..500), 4));
    // The latest again starts over, with what was printed since.
    let latest = phone.read(None).unwrap();
    assert!(latest.lines.ends_with(&rows(499..509)));
    assert!(latest.above.is_some());
}

#[test]
fn output_between_the_screen_and_what_is_above_it_leaves_no_gap() {
    let terminal = Terminal::new(100);
    terminal.lock().unwrap().busy = 3;
    let phone = Phone::reading(terminal);
    let latest = phone.read(None).unwrap();
    let first = latest.lines[0].strip_prefix("row ").unwrap();
    let first: usize = first.parse().unwrap();
    assert_eq!(latest.lines, rows(first..first + latest.lines.len()));
}

#[test]
fn a_program_that_draws_the_whole_screen_has_nothing_above_it() {
    let phone = Phone::reading(Terminal::new(100));
    let before = phone.read(None).unwrap();
    phone.terminal().alternate_screen = true;
    assert_eq!(
        phone.read(None).unwrap(),
        api::TerminalHistory {
            columns: 80,
            lines: rows(90..100),
            above: None,
        }
    );
    // What was printed before it can be read once it is gone.
    assert_eq!(phone.read(Some(&before)), Err(api::ErrorCode::Unavailable));
    phone.terminal().alternate_screen = false;
    assert_eq!(read_up(&phone, before).0, rows(0..100));
}

#[test]
fn output_that_was_laid_out_anew_has_to_be_read_again() {
    let phone = Phone::reading(Terminal::new(100));
    let latest = phone.read(None).unwrap();
    for row in &mut phone.terminal().printed {
        row.push_str(" anew");
    }
    for _ in 0..2 {
        assert_eq!(phone.read(Some(&latest)), Err(api::ErrorCode::NotFound));
    }
    let latest = phone.read(None).unwrap();
    assert_eq!(latest.lines.last().unwrap(), "row 99 anew");
}

#[test]
fn a_page_that_could_not_be_read_can_be_asked_for_again() {
    let phone = Phone::reading(Terminal::new(400));
    let latest = phone.read(None).unwrap();
    phone.terminal().drops = 1;
    assert_eq!(phone.read(Some(&latest)), Err(api::ErrorCode::Unavailable));
    phone.terminal().print(5);
    assert_eq!(read_up(&phone, latest).0, rows(0..400));
}

#[test]
fn a_later_watch_reads_on_from_where_the_last_one_was() {
    let mut phone = Phone::reading(Terminal::new(600));
    let latest = phone.read(None).unwrap();
    let above = phone.read(Some(&latest)).unwrap();
    phone.terminal().print(40);
    phone.watch_again();
    let (mut read, _) = read_up(&phone, above);
    read.extend(latest.lines);
    assert_eq!(read, rows(0..600));
}

#[test]
fn a_full_terminal_that_drops_its_oldest_rows_is_read_to_the_first_it_keeps() {
    let terminal = Terminal::new(400);
    terminal.lock().unwrap().keeps = 400;
    let mut phone = Phone::reading(terminal);
    let latest = phone.read(None).unwrap();
    // The rows read last move up by several screens, for the client that
    // read them and for one that has to look for them.
    for again in [false, true] {
        phone.terminal().print(75);
        if again {
            phone.watch_again();
        }
        let above = phone.read(Some(&latest)).unwrap();
        let joined = [above.lines, latest.lines.clone()].concat();
        assert_eq!(joined, rows(400 - joined.len()..400));
    }
    // And while it reads, each time it scrolls, until the rows it read last
    // are dropped too.
    phone.terminal().busy = 3;
    let mut last = phone.read(None).unwrap();
    let mut read = last.lines.clone();
    while last.above.is_some() {
        let Ok(page) = phone.read(Some(&last)) else {
            break;
        };
        read.splice(0..0, page.lines.iter().cloned());
        last = page;
    }
    assert!(read.len() > 100);
    let first: usize = read[0].strip_prefix("row ").unwrap().parse().unwrap();
    assert_eq!(read, rows(first..first + read.len()));
    // Rows that were dropped have nothing above them any more.
    phone.terminal().print(400);
    assert_eq!(phone.read(Some(&latest)), Err(api::ErrorCode::NotFound));
}

#[test]
fn a_place_is_read_back_as_it_was_written() {
    let place = Place {
        row: u64::MAX,
        columns: 80,
        rows: 8,
        says: 0xab,
    };
    assert_eq!(place.to_string().parse::<Place>(), Ok(place));
    for wrong in ["", "1-80-8", "1-80-8-ab-", "1-80-8-xyz", "-1-80-8-ab"] {
        let error = wrong.parse::<Place>().unwrap_err();
        assert_eq!(error.code, api::ErrorCode::BadRequest, "{wrong}");
    }
}
